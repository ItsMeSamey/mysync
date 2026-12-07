//! Typed requests and responses for one Provider-owned underlay generation.
#![forbid(unsafe_code)]
use super::wire::{HandoffTicket, LeaseBinding};
use crate::protocol::SessionOperationId;
use crate::vpn::ClientConfiguration;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnderlayProviderIdentity {
    pub provider_instance_id: String,
    pub provider_generation: u64,
    pub account_id: String,
    pub provider_uid: u32,
    pub provider_pid: u32,
}

/// Read-only snapshot of the original Provider's selected host DNS policy.
/// This does not register an exit node or authorize traffic by itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VpnDnsServiceStatus {
    pub provider_instance_id: String,
    pub provider_generation: u64,
    pub policy_revision: u64,
    pub capability: Option<crate::vpn::DnsServiceCapability>,
    pub unavailable: Option<VpnDnsUnavailable>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VpnDnsUnavailable {
    DiscoveryUnavailable,
    NoUsableUpstream,
    UnsupportedPolicy,
}

impl std::fmt::Display for VpnDnsUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::DiscoveryUnavailable => "discovery_unavailable",
            Self::NoUsableUpstream => "no_usable_upstream",
            Self::UnsupportedPolicy => "unsupported_policy",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareUnderlay {
    pub operation_id: SessionOperationId,
    pub provider_instance_id: String,
    pub provider_generation: u64,
    pub account_id: String,
    pub session_id: String,
    pub peer_account_id: String,
    pub peer_id: String,
    pub configuration: ClientConfiguration,
    pub config_digest: String,
    /// Bounded 1..=120 seconds until attachment; the Provider uses a monotonic clock.
    pub attach_timeout_secs: u16,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedUnderlay {
    pub binding: LeaseBinding,
    pub listener_path: String,
    pub provider_uid: u32,
    pub provider_pid: u32,
    pub ticket: HandoffTicket,
    pub attach_timeout_secs: u16,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindUnderlayHelper {
    pub binding: LeaseBinding,
    /// The GUI must retain its original Child through cleanup. This is checked
    /// against kernel SO_PEERCRED after exec; it is not a claimed Hello PID.
    pub retained_child_pid: u32,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnderlayQuery {
    pub provider_instance_id: String,
    pub provider_generation: u64,
    pub operation_id: SessionOperationId,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetireUnderlayOperationsThrough {
    pub provider_instance_id: String,
    pub provider_generation: u64,
    pub namespace: String,
    pub through: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnderlayRetirementQuery {
    pub provider_instance_id: String,
    pub provider_generation: u64,
    pub namespace: String,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnderlayPhase {
    Preparing,
    WaitingForHelper,
    Protecting,
    Ready,
    Suspended,
    Revoked,
    Closing,
    CleanupPending,
    Closed,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnderlayStatus {
    pub binding: LeaseBinding,
    pub phase: UnderlayPhase,
    pub coverage_revision: u64,
    pub helper_bound: bool,
    pub cleanup_pending: bool,
    /// Bounded static diagnostic codes; never helper frames, tickets or bearer data.
    pub diagnostics: Vec<String>,
}
