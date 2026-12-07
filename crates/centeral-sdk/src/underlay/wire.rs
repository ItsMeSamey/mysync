//! Shared Provider/helper framing. These DTOs do not authenticate a connection.
#![forbid(unsafe_code)]
use crate::protocol::SessionOperationId;
use serde::{Deserialize, Serialize};

pub const MAX_CONTROL_BYTES: usize = 4096;
pub const MAX_DESCRIPTOR_METADATA_BYTES: usize = 2048;
pub const CONTROL_MAGIC: [u8; 6] = *b"CVUC\x01\x00";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseBinding {
    pub provider_instance_id: String,
    pub provider_generation: u64,
    pub account_id: String,
    pub session_id: String,
    pub owner_app_id: String,
    pub peer_account_id: String,
    pub peer_id: String,
    pub operation_id: SessionOperationId,
    pub lease_id: String,
    pub underlay_epoch: u64,
    pub config_digest: String,
}
impl LeaseBinding {
    pub fn is_valid(&self) -> bool {
        let ids = [
            &self.provider_instance_id,
            &self.account_id,
            &self.session_id,
            &self.owner_app_id,
            &self.peer_account_id,
            &self.peer_id,
            &self.lease_id,
        ];
        ids.into_iter().all(|value| {
            !value.is_empty() && value.len() <= 128 && !value.chars().any(char::is_control)
        }) && self.provider_generation != 0
            && self.underlay_epoch != 0
            && self.operation_id.is_valid()
            && self.config_digest.len() == 64
            && self
                .config_digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HandoffTicket(pub [u8; 32]);
impl std::fmt::Debug for HandoffTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HandoffTicket([REDACTED])")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub binding: LeaseBinding,
    pub ticket: HandoffTicket,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Accepted {
    pub binding: LeaseBinding,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllocatedPolicy {
    pub transport_mark: u32,
    pub route_table: u32,
    pub rule_priority: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SocketPurpose {
    ProviderTransport,
    DisposableDns,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SocketKind {
    UdpV4,
    UdpV6,
    TcpV4,
    TcpV6,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SocketIdentity {
    pub device: u64,
    pub inode: u64,
    pub kind: SocketKind,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DescriptorMetadata {
    pub binding: LeaseBinding,
    pub sequence: u64,
    pub purpose: SocketPurpose,
    pub identity: SocketIdentity,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DescriptorState {
    Unknown,
    Retained,
    Protected,
    CleanupPending,
    Released,
    Rejected,
}

/// Control uses an eight-byte header: CONTROL_MAGIC followed by a big-endian u16
/// JSON length (1..=4096). No ancillary FDs are accepted on control frames. Descriptor
/// traffic uses the existing CVFD frame and exactly one SCM_RIGHTS descriptor.
/// One retained reader/writer per stream must preserve partial offsets across waits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlPacket {
    Hello(Hello),
    Accepted(Accepted),
    PreparationClosed {
        binding: LeaseBinding,
    },
    PolicyOffer {
        binding: LeaseBinding,
        policy: AllocatedPolicy,
    },
    OwnedClientLink {
        binding: LeaseBinding,
        policy: AllocatedPolicy,
        ifindex: u32,
        name: String,
    },
    OwnedClientLinkAccepted {
        binding: LeaseBinding,
        policy: AllocatedPolicy,
        ifindex: u32,
        name: String,
    },
    OwnedClientLinkRejected {
        binding: LeaseBinding,
        policy: AllocatedPolicy,
        ifindex: u32,
        name: String,
    },
    UnderlayReady {
        binding: LeaseBinding,
        coverage_revision: u64,
        policy: AllocatedPolicy,
    },
    UnderlayRevoked {
        binding: LeaseBinding,
        coverage_revision: u64,
        policy: AllocatedPolicy,
    },
    HelperHealthLost {
        binding: LeaseBinding,
        policy: AllocatedPolicy,
    },
    UnderlayReleased {
        binding: LeaseBinding,
        coverage_revision: u64,
        policy: AllocatedPolicy,
    },
    UnderlayReleaseAccepted {
        binding: LeaseBinding,
        coverage_revision: u64,
        policy: AllocatedPolicy,
    },
    QueryDescriptor {
        metadata: DescriptorMetadata,
    },
    DescriptorStatus {
        metadata: DescriptorMetadata,
        state: DescriptorState,
    },
    ResolverReferencesClosed {
        metadata: DescriptorMetadata,
    },
    TransportReferencesClosed {
        metadata: DescriptorMetadata,
    },
    Stop {
        binding: LeaseBinding,
    },
    CleanupStatus {
        binding: LeaseBinding,
        routes_removed: bool,
        dns_removed: bool,
        marks_restored: bool,
        descriptors_closed: bool,
    },
    Rejected {
        code: RejectionCode,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectionCode {
    InvalidFrame,
    InvalidBinding,
    InvalidPeer,
    Expired,
    AlreadyAttached,
    UnknownDescriptor,
    SequenceConflict,
    CleanupPending,
}

pub fn encode_control(packet: &ControlPacket) -> Result<Vec<u8>, &'static str> {
    let payload = serde_json::to_vec(packet).map_err(|_| "control serialization failed")?;
    if payload.is_empty() || payload.len() > MAX_CONTROL_BYTES {
        return Err("control frame too large");
    }
    let mut frame = CONTROL_MAGIC.to_vec();
    frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    frame.extend(payload);
    Ok(frame)
}
pub fn decode_control(frame: &[u8]) -> Result<ControlPacket, &'static str> {
    if frame.len() < 8 || frame[..6] != CONTROL_MAGIC {
        return Err("invalid control header");
    }
    let length = usize::from(u16::from_be_bytes([frame[6], frame[7]]));
    if length == 0 || length > MAX_CONTROL_BYTES || frame.len() != length + 8 {
        return Err("invalid control length");
    }
    serde_json::from_slice(&frame[8..]).map_err(|_| "invalid control payload")
}
