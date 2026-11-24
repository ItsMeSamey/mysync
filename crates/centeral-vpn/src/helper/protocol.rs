//! Staged local helper ABI; no Provider credentials, account keys, commands, paths or rule text.
//! Both endpoints parse incrementally so cancellation never discards half a frame.
#![forbid(unsafe_code)]

use centeral_sdk::vpn::{
    DnsServiceCapability, ExitDestinationPolicy, PacketDirection, PacketPolicy, VpnError,
};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub const HELPER_PATH: &str = "/usr/libexec/centeral-vpn-helper";
pub const PKEXEC_PATH: &str = "/usr/bin/pkexec";
pub const JOURNAL_DIRECTORY: &str = "/run/centeral-vpn";
pub const CONFIG_PATH: &str = "/etc/centeral/vpn-helper.json";
pub const MAX_PACKET: usize = 9000;
pub const MAX_CONTROL: usize = 2048;
pub const MAX_LEASE_SECONDS: u32 = 86_400;
pub const HEARTBEAT_SECONDS: u64 = 5;
pub const OWNER_DEADLINE_SECONDS: u64 = 15;
const HEADER: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    InternetOnly,
    InternetAndPrivateNetworks,
}

impl Access {
    pub fn argument(self) -> &'static str {
        match self {
            Self::InternetOnly => "--internet-only-stdio-v1",
            Self::InternetAndPrivateNetworks => "--private-networks-stdio-v1",
        }
    }
    pub fn from_argument(argument: &str) -> Result<Self, Error> {
        match argument {
            "--internet-only-stdio-v1" => Ok(Self::InternetOnly),
            "--private-networks-stdio-v1" => Ok(Self::InternetAndPrivateNetworks),
            _ => Err(Error::InvalidRequest),
        }
    }
    pub fn sdk_policy(self) -> ExitDestinationPolicy {
        match self {
            Self::InternetOnly => ExitDestinationPolicy::InternetOnly,
            Self::InternetAndPrivateNetworks => ExitDestinationPolicy::InternetAndPrivateNetworks,
        }
    }
    pub fn permits(self, address: IpAddr) -> bool {
        self.sdk_policy().allows(address)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseId(pub [u8; 16]);

/// Administrator-owned optional allocation pool. Never accepted from an Open request.
/// At most 64 independently checked /126 candidates; no prefix discovery or routing assumption.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ipv6Pool {
    pub base: Ipv6Addr,
    pub prefix: u8,
}
impl Ipv6Pool {
    pub fn validate(self) -> Result<(), Error> {
        if !(120..=126).contains(&self.prefix) || !self.base.is_unique_local() {
            return Err(Error::InvalidRequest);
        }
        let mask = u128::MAX << (128 - self.prefix);
        if u128::from(self.base) & !mask != 0 {
            return Err(Error::InvalidRequest);
        }
        Ok(())
    }
}

/// Exact paired ULA addresses in the root-owned NAT66 lease, not a routed prefix grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ipv6Lease {
    pub host: Ipv6Addr,
    pub client: Ipv6Addr,
}
impl Ipv6Lease {
    pub fn validate(self) -> Result<(), Error> {
        let host = u128::from(self.host);
        let client = u128::from(self.client);
        if !self.host.is_unique_local()
            || !self.client.is_unique_local()
            || host & 3 != 1
            || client != host + 1
        {
            return Err(Error::InvalidRequest);
        }
        Ok(())
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenRequest {
    /// Fresh frontend correlation nonce, not an authorization capability.
    pub request_nonce: [u8; 16],
    pub access: Access,
    pub mtu: u16,
    /// Absolute lifetime begins at Offer; Ping never extends it. Also capped by root policy.
    pub lifetime_seconds: u32,
    /// Explicit request; false retains the original IPv4-only wire shape.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ipv6: bool,
    pub dns: Vec<IpAddr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_service: Option<DnsServiceCapability>,
}
impl OpenRequest {
    pub fn validate(
        &self,
        consented_mode: Access,
        configured_max_seconds: u32,
    ) -> Result<(), Error> {
        if self.access != consented_mode
            || !(1280..=9000).contains(&self.mtu)
            || self.lifetime_seconds == 0
            || self.lifetime_seconds > MAX_LEASE_SECONDS
            || self.lifetime_seconds > configured_max_seconds
            || self.dns.is_empty()
            || self.dns.len() > 4
            || self.dns_service.as_ref().is_some_and(|service| {
                service.validate().is_err() || service.resolver_addresses != self.dns
            })
            || (!self.ipv6 && self.dns.iter().any(IpAddr::is_ipv6))
            || self.dns.iter().any(|address| {
                !self.access.permits(*address)
                    && !self
                        .dns_service
                        .as_ref()
                        .is_some_and(|service| service.allows_resolver(*address))
            })
            || self
                .dns
                .iter()
                .enumerate()
                .any(|(index, value)| self.dns[..index].contains(value))
        {
            return Err(Error::InvalidRequest);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ClientControl {
    Open(OpenRequest),
    Activate { lease_id: LeaseId },
    Ping { lease_id: LeaseId, sequence: u64 },
    Close { lease_id: LeaseId },
    RetryCleanup { lease_id: LeaseId },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkOffer {
    pub request_nonce: [u8; 16],
    pub lease_id: LeaseId,
    pub invoking_uid: u32,
    pub host: Ipv4Addr,
    pub client: Ipv4Addr,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipv6: Option<Ipv6Lease>,
    pub mtu: u16,
    pub dns: Vec<IpAddr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_service: Option<DnsServiceCapability>,
    pub access: Access,
    pub lifetime_seconds: u32,
}
impl NetworkOffer {
    pub(crate) fn exit_network(&self) -> centeral_sdk::vpn::ExitNetwork {
        centeral_sdk::vpn::ExitNetwork {
            mtu: self.mtu,
            ipv4: self.client,
            ipv6: self.ipv6.map(|pair| pair.client),
            dns: self.dns.clone(),
            dns_service: self.dns_service.clone(),
        }
    }
    pub fn validate(&self, open: &OpenRequest, expected_uid: u32) -> Result<(), Error> {
        open.validate(open.access, MAX_LEASE_SECONDS)?;
        let host = u32::from(self.host);
        let client = u32::from(self.client);
        let octets = self.host.octets();
        if self.request_nonce != open.request_nonce
            || self.invoking_uid != expected_uid
            || self.access != open.access
            || self.mtu != open.mtu
            || self.dns != open.dns
            || self.dns_service != open.dns_service
            || self.lifetime_seconds == 0
            || self.lifetime_seconds > open.lifetime_seconds
            || host & !3 != client & !3
            || host == client
            || !matches!(host & 3, 1 | 2)
            || !matches!(client & 3, 1 | 2)
            || !(self.host.is_private() || (octets[0] == 100 && (64..=127).contains(&octets[1])))
            || self.dns.contains(&self.host.into())
            || self.dns.contains(&self.client.into())
            || self.ipv6.is_some() != open.ipv6
            || self.ipv6.is_some_and(|lease| {
                lease.validate().is_err()
                    || self.dns.contains(&lease.host.into())
                    || self.dns.contains(&lease.client.into())
            })
        {
            return Err(Error::InvalidRequest);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum HelperControl {
    Offer(NetworkOffer),
    Ready {
        lease_id: LeaseId,
    },
    Pong {
        lease_id: LeaseId,
        sequence: u64,
    },
    Closed {
        lease_id: LeaseId,
        outcome: CleanupOutcome,
    },
    CleanupPending {
        lease_id: LeaseId,
        outcome: CleanupOutcome,
    },
    Failed {
        code: FailureCode,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CleanupOutcome {
    pub packet_workers_joined: bool,
    pub tun_closed: bool,
    pub owned_firewall_removed: bool,
    pub connected_route_absent: bool,
    pub journal_finalized: bool,
}
impl CleanupOutcome {
    pub fn complete(&self) -> bool {
        self.packet_workers_joined
            && self.tun_closed
            && self.owned_firewall_removed
            && self.connected_route_absent
            && self.journal_finalized
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureCode {
    WrongInvocation,
    InvalidRequest,
    CapabilityUnavailable,
    ForwardingDisabled,
    PoolUnavailable,
    PolicyRejected,
    OwnerDisconnected,
    Cancelled,
    LeaseExpired,
    SetupFailed,
    CleanupPending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidFrame,
    TooLarge,
    InvalidRequest,
    PolicyDrop,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Error {}

/// Local OS identity verified by the helper, never copied from OpenRequest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvokingUser(u32);
impl InvokingUser {
    /// The caller supplies values obtained through safe OS APIs at entry; no IPC fields participate.
    /// SO_PEERCRED is taken from the inherited socket endpoint, PKEXEC_UID from sanitized pkexec env.
    pub fn verified(
        real_uid: u32,
        effective_uid: u32,
        pkexec_uid: u32,
        peer_uid: u32,
        stdin_stdout_same_socket: bool,
    ) -> Result<Self, Error> {
        if real_uid != 0
            || effective_uid != 0
            || pkexec_uid == 0
            || pkexec_uid != peer_uid
            || !stdin_stdout_same_socket
        {
            return Err(Error::InvalidRequest);
        }
        Ok(Self(pkexec_uid))
    }
    pub fn uid(self) -> u32 {
        self.0
    }
}

/// Never derive Debug over packet contents: root helper diagnostics must not expose traffic.
pub enum Frame {
    Client(ClientControl),
    Helper(HelperControl),
    Packet(Vec<u8>),
}
impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Client(_) => f.write_str("ClientControl"),
            Self::Helper(_) => f.write_str("HelperControl"),
            Self::Packet(bytes) => f
                .debug_struct("Packet")
                .field("bytes", &bytes.len())
                .finish(),
        }
    }
}

impl Frame {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let (tag, body, limit) = match self {
            Self::Client(value) => (
                1,
                serde_json::to_vec(value).map_err(|_| Error::InvalidFrame)?,
                MAX_CONTROL,
            ),
            Self::Helper(value) => (
                2,
                serde_json::to_vec(value).map_err(|_| Error::InvalidFrame)?,
                MAX_CONTROL,
            ),
            Self::Packet(bytes) => (3, bytes.clone(), MAX_PACKET),
        };
        if body.is_empty() || body.len() > limit {
            return Err(Error::TooLarge);
        }
        let length = u16::try_from(body.len()).map_err(|_| Error::TooLarge)?;
        let mut output = Vec::with_capacity(HEADER + body.len());
        output.extend_from_slice(b"CVHL");
        output.extend_from_slice(&[1, tag]);
        output.extend_from_slice(&length.to_be_bytes());
        output.extend_from_slice(&body);
        Ok(output)
    }
}

#[derive(Default)]
pub struct Decoder {
    pending: Vec<u8>,
}
impl Decoder {
    /// Runner reads at most MAX_PACKET + HEADER bytes per syscall and retains this decoder.
    /// Total buffered bytes are bounded; split frames and EOF cannot be mistaken for successful close.
    pub fn push(&mut self, input: &[u8]) -> Result<Vec<Frame>, Error> {
        if input.len() > MAX_PACKET + HEADER
            || self.pending.len() + input.len() > 2 * (MAX_PACKET + HEADER)
        {
            return Err(Error::TooLarge);
        }
        self.pending.extend_from_slice(input);
        let mut output = Vec::new();
        let mut consumed = 0;
        loop {
            let remaining = &self.pending[consumed..];
            if remaining.len() < HEADER {
                break;
            }
            if &remaining[..4] != b"CVHL" || remaining[4] != 1 {
                return Err(Error::InvalidFrame);
            }
            let tag = remaining[5];
            let length = usize::from(u16::from_be_bytes([remaining[6], remaining[7]]));
            let limit = match tag {
                1 | 2 => MAX_CONTROL,
                3 => MAX_PACKET,
                _ => return Err(Error::InvalidFrame),
            };
            if length == 0 || length > limit {
                return Err(Error::TooLarge);
            }
            if remaining.len() < HEADER + length {
                break;
            }
            let body = &remaining[HEADER..HEADER + length];
            output.push(match tag {
                1 => Frame::Client(serde_json::from_slice(body).map_err(|_| Error::InvalidFrame)?),
                2 => Frame::Helper(serde_json::from_slice(body).map_err(|_| Error::InvalidFrame)?),
                3 => Frame::Packet(body.to_vec()),
                _ => unreachable!(),
            });
            consumed += HEADER + length;
        }
        drop(self.pending.drain(..consumed));
        Ok(output)
    }
    pub fn partial_frame(&self) -> bool {
        !self.pending.is_empty()
    }
}

/// Defense in depth inside the privileged helper. SDK admission remains in the unprivileged frontend.
pub fn validate_packet(
    packet: &[u8],
    offer: &NetworkOffer,
    from_client: bool,
) -> Result<(), Error> {
    PacketPolicy {
        mtu: offer.mtu,
        ipv4: offer.client,
        ipv6: offer.ipv6.map(|lease| lease.client),
        dns_service: offer.dns_service.as_ref(),
        destination_policy: offer.access.sdk_policy(),
    }
    .validate(
        packet,
        if from_client {
            PacketDirection::FromClient
        } else {
            PacketDirection::ToClient
        },
    )
    .map_err(|error| match error {
        VpnError::Permission => Error::PolicyDrop,
        _ => Error::InvalidFrame,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn open() -> OpenRequest {
        OpenRequest {
            request_nonce: [7; 16],
            access: Access::InternetOnly,
            mtu: 1280,
            lifetime_seconds: 600,
            ipv6: false,
            dns: vec![Ipv4Addr::new(1, 1, 1, 1).into()],
            dns_service: None,
        }
    }
    #[test]
    fn partial_frames_are_retained_without_replaying_controls() {
        let encoded = Frame::Client(ClientControl::Open(open())).encode().unwrap();
        let mut reader = Decoder::default();
        assert!(reader.push(&encoded[..3]).unwrap().is_empty());
        assert!(reader.partial_frame());
        assert_eq!(reader.push(&encoded[3..]).unwrap().len(), 1);
        assert!(!reader.partial_frame());
        assert!(reader.push(&[]).unwrap().is_empty());
    }
    #[test]
    fn consent_mode_cannot_be_broadened_by_the_ipc_request() {
        let mut request = open();
        request.access = Access::InternetAndPrivateNetworks;
        assert_eq!(
            request.validate(Access::InternetOnly, 600),
            Err(Error::InvalidRequest)
        );
    }
    #[test]
    fn malformed_header_is_rejected_before_body_allocation() {
        let mut reader = Decoder::default();
        assert!(reader.push(b"CVHL\x01\x03\xff\xff").is_err());
    }
    #[test]
    fn invoking_uid_must_match_the_inherited_socket_peer() {
        assert!(InvokingUser::verified(0, 0, 1000, 1001, true).is_err());
        assert!(InvokingUser::verified(0, 0, 1000, 1000, false).is_err());
        assert_eq!(
            InvokingUser::verified(0, 0, 1000, 1000, true)
                .unwrap()
                .uid(),
            1000
        );
    }
    #[test]
    fn cleanup_is_not_complete_merely_because_tun_closed() {
        let outcome = CleanupOutcome {
            packet_workers_joined: true,
            tun_closed: true,
            owned_firewall_removed: false,
            connected_route_absent: true,
            journal_finalized: false,
        };
        assert!(!outcome.complete());
    }
    #[test]
    fn ipv4_source_routes_drop_in_both_modes_without_host_sysctl_assumptions() {
        let request = open();
        let mut offer = NetworkOffer {
            request_nonce: request.request_nonce,
            lease_id: LeaseId([9; 16]),
            invoking_uid: 1000,
            host: Ipv4Addr::new(100, 90, 0, 1),
            client: Ipv4Addr::new(100, 90, 0, 2),
            ipv6: None,
            mtu: 1280,
            dns: request.dns,
            dns_service: request.dns_service,
            access: Access::InternetOnly,
            lifetime_seconds: 600,
        };
        let mut packet = vec![0u8; 24];
        packet[0] = 0x46;
        packet[3] = 24;
        packet[12..16].copy_from_slice(&offer.client.octets());
        packet[16..20].copy_from_slice(&[1, 1, 1, 1]);
        packet[21] = 3;
        packet[22] = 4;
        for access in [Access::InternetOnly, Access::InternetAndPrivateNetworks] {
            offer.access = access;
            for kind in [131, 137] {
                packet[20] = kind;
                assert_eq!(
                    validate_packet(&packet, &offer, true),
                    Err(Error::PolicyDrop)
                );
            }
        }
        packet[20..24].copy_from_slice(&[1, 7, 2, 0]);
        assert!(validate_packet(&packet, &offer, true).is_ok());
        packet[22] = 8;
        assert_eq!(
            validate_packet(&packet, &offer, true),
            Err(Error::InvalidFrame)
        );
    }
    #[test]
    fn dns_capability_is_exact_and_offer_cannot_replace_approved_endpoints() {
        let mut request = open();
        request.dns = vec!["192.168.1.1".parse().unwrap()];
        assert!(request.validate(Access::InternetOnly, 600).is_err());
        request.dns_service = Some(DnsServiceCapability {
            mode: Default::default(),
            resolver_addresses: request.dns.clone(),
        });
        assert!(request.validate(Access::InternetOnly, 600).is_ok());
        let mut offer = NetworkOffer {
            request_nonce: request.request_nonce,
            lease_id: LeaseId([9; 16]),
            invoking_uid: 1000,
            host: "100.90.0.1".parse().unwrap(),
            client: "100.90.0.2".parse().unwrap(),
            ipv6: None,
            mtu: 1280,
            dns: request.dns.clone(),
            dns_service: request.dns_service.clone(),
            access: Access::InternetOnly,
            lifetime_seconds: 600,
        };
        assert!(offer.validate(&request, 1000).is_ok());
        offer.dns_service = None;
        assert!(offer.validate(&request, 1000).is_err());
        assert!(!request.access.permits(request.dns[0]));
    }
    #[test]
    fn helper_general_policy_uses_reviewed_reserved_and_anycast_rules() {
        for access in [Access::InternetOnly, Access::InternetAndPrivateNetworks] {
            assert!(!access.permits("0.1.2.3".parse().unwrap()));
            assert!(!access.permits("240.1.2.3".parse().unwrap()));
        }
        assert!(!Access::InternetOnly.permits("192.0.0.8".parse().unwrap()));
        for ip in ["192.0.0.9", "192.0.0.10"] {
            assert!(Access::InternetOnly.permits(ip.parse().unwrap()));
        }
    }
}
