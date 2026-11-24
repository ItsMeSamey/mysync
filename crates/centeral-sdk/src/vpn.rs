//! IP packet framing and explicit exit-node admission for Centeral sessions.
//!
//! This module does not create a TUN device, change routes, or enable forwarding.
//! A platform backend must first obtain ordinary VPN consent and own its routes,
//! DNS configuration, packet workers and teardown. A connected Centeral account
//! alone is never an exit-node grant. Use `Client::session_peer` for the peer
//! identity; session metadata is not an authenticated identity source.

use crate::protocol::{SessionPeerRecord, SessionRecord, SessionStatus, SessionTransport};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

mod configuration;
mod dns_service;
pub use configuration::{ClientConfiguration, ClientDnsPolicy, configuration_digest};
pub use dns_service::{DnsServiceCapability, DnsServiceMode};

/// Advisory report only. A fresh report never grants a session or OS permission.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostAvailability {
    #[default]
    Unknown,
    Accepting,
    NotAccepting,
}

/// Remaining monotonic lifetime at the original local Provider. Consumers must
/// anchor it at their IPC request start, never extend it from response arrival.
/// Values outside 1..=2000ms are Unknown; this is not authorization.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostAvailabilityObservation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_dns: Option<SystemDnsOffer>,
    pub generation: u64,
    pub availability: HostAvailability,
    pub valid_for_millis: u64,
}

/// One ephemeral Android proxy owner. The revision stays stable for its lifetime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemDnsOffer {
    pub endpoint: std::net::Ipv4Addr,
    pub revision: u64,
}
impl SystemDnsOffer {
    pub fn validate(&self) -> Result<(), VpnError> {
        if self.revision == 0 || self.revision >= (1u64 << 53) {
            return Err(VpnError::Permission);
        }
        DnsServiceCapability::android_system_proxy(self.endpoint).validate()
    }
    pub fn matches_metadata(&self, fields: &std::collections::BTreeMap<String, String>) -> bool {
        fields
            .get("vpn_dns_mode")
            .is_some_and(|v| v == "android_system_proxy")
            && fields.get("vpn_dns_endpoint") == Some(&self.endpoint.to_string())
            && fields.get("vpn_dns_revision") == Some(&self.revision.to_string())
    }
}

pub const PROTOCOL: &str = "centeral.vpn.ip.v1";
pub const DEFAULT_MTU: u16 = 1280;
pub const MAX_MTU: u16 = 9000;
const HEADER_LEN: usize = 8;
const MAGIC: &[u8; 4] = b"CVPN";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VpnError {
    #[error("VPN configuration is invalid: {0}")]
    Configuration(&'static str),
    #[error("The session is not an admitted VPN datagram session")]
    Session,
    #[error("The authenticated peer does not have this exit-node grant")]
    Permission,
    #[error("The exit-node grant has expired or been revoked")]
    Revoked,
    #[error("The VPN packet is invalid: {0}")]
    Packet(&'static str),
}

/// Addresses allocated by the exit node to one client lease.
///
/// Both defaults must be routed through the VPN when `ipv6` is present. If it is
/// absent, the platform backend must block IPv6 rather than allow it to bypass
/// the VPN. DNS is explicit; falling back to the physical network's DNS is not a
/// valid implementation of this configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExitNetwork {
    pub mtu: u16,
    pub ipv4: Ipv4Addr,
    pub ipv6: Option<Ipv6Addr>,
    pub dns: Vec<IpAddr>,
    /// Explicit DNS-only permission; never implies general access to a private network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_service: Option<DnsServiceCapability>,
}

impl ExitNetwork {
    pub fn validate(&self) -> Result<(), VpnError> {
        if !(DEFAULT_MTU..=MAX_MTU).contains(&self.mtu) {
            return Err(VpnError::Configuration("MTU must be between 1280 and 9000"));
        }
        if !usable_address(self.ipv4.into())
            || self
                .ipv6
                .is_some_and(|address| !usable_address(address.into()))
        {
            return Err(VpnError::Configuration("client address must be unicast"));
        }
        if self.dns.is_empty() || self.dns.len() > 4 {
            return Err(VpnError::Configuration(
                "one to four DNS servers are required",
            ));
        }
        for (index, address) in self.dns.iter().enumerate() {
            if !usable_address(*address)
                || (address.is_ipv6() && self.ipv6.is_none())
                || self.dns[..index].contains(address)
            {
                return Err(VpnError::Configuration(
                    "DNS address is unsupported or duplicated",
                ));
            }
        }
        if let Some(service) = &self.dns_service {
            service.validate()?;
            if service.is_system_proxy()
                && (self.ipv6.is_some() || self.dns.contains(&self.ipv4.into()))
            {
                return Err(VpnError::Configuration(
                    "system DNS requires a separate IPv4 endpoint",
                ));
            }
            if service.resolver_addresses != self.dns {
                return Err(VpnError::Configuration(
                    "DNS capability must match advertised resolvers",
                ));
            }
        }
        Ok(())
    }

    pub fn uses_android_system_dns(&self) -> bool {
        self.dns_service
            .as_ref()
            .is_some_and(DnsServiceCapability::is_system_proxy)
    }

    pub fn validate_destination_policy(
        &self,
        policy: ExitDestinationPolicy,
    ) -> Result<(), VpnError> {
        self.validate()?;
        if self.uses_android_system_dns() && policy != ExitDestinationPolicy::InternetOnly {
            return Err(VpnError::Permission);
        }
        if self.dns.iter().any(|address| {
            !policy.allows(*address)
                && !self
                    .dns_service
                    .as_ref()
                    .is_some_and(|service| service.allows_resolver(*address))
        }) {
            return Err(VpnError::Permission);
        }
        Ok(())
    }

    /// Packet scope only: callers separately retain authenticated admission and expiry.
    pub fn validate_packet_policy(
        &self,
        packet: &[u8],
        direction: PacketDirection,
        policy: ExitDestinationPolicy,
    ) -> Result<(), VpnError> {
        PacketPolicy {
            mtu: self.mtu,
            ipv4: self.ipv4,
            ipv6: self.ipv6,
            dns_service: self.dns_service.as_ref(),
            destination_policy: policy,
        }
        .validate(packet, direction)
    }
}

/// Borrowed packet policy for the backend hot path: no per-packet DNS vector copy.
/// This view is not authentication or a lease. Its owner must validate configuration
/// and retain the exact negotiated grant, Provider identity, expiry and lifecycle.
#[derive(Clone, Copy, Debug)]
pub struct PacketPolicy<'a> {
    pub mtu: u16,
    pub ipv4: Ipv4Addr,
    pub ipv6: Option<Ipv6Addr>,
    pub dns_service: Option<&'a DnsServiceCapability>,
    pub destination_policy: ExitDestinationPolicy,
}
impl PacketPolicy<'_> {
    /// Packet scope only, not conntrack. Legacy incoming IPv4 ICMP control is preserved.
    pub fn validate(&self, packet: &[u8], direction: PacketDirection) -> Result<(), VpnError> {
        if packet.len() > usize::from(self.mtu) {
            return Err(VpnError::Packet("exceeds negotiated MTU"));
        }
        let (source, destination) = packet_addresses(packet)?;
        if source.is_ipv6() && self.ipv6.is_none() {
            return Err(VpnError::Packet("IPv6 was not negotiated"));
        }
        let client = match direction {
            PacketDirection::FromClient => source,
            PacketDirection::ToClient => destination,
        };
        if !self.contains_client(client) {
            return Err(VpnError::Packet(
                "packet does not belong to this client lease",
            ));
        }
        if source.is_ipv6() {
            return self.validate_ipv6(packet, direction, source, destination);
        }
        let remote = match direction {
            PacketDirection::FromClient => destination,
            PacketDirection::ToClient => source,
        };
        if let Some(service) = self.dns_service.filter(|service| service.is_system_proxy()) {
            service.validate_proxy_packet(packet, direction, remote)?;
        }
        if direction == PacketDirection::FromClient && !self.destination_policy.allows(destination)
        {
            match self.dns_service {
                Some(service) if service.permits_packet(packet, direction)? => {}
                _ => return Err(VpnError::Permission),
            }
        }
        if direction == PacketDirection::ToClient
            && !self.destination_policy.allows(source)
            && let Some(service) = self.dns_service
            && service.allows_resolver(source)
            && !dns_service::legacy_icmp_control(packet)
            && !service.permits_packet(packet, direction)?
        {
            return Err(VpnError::Permission);
        }
        Ok(())
    }

    // Bounded supported IPv6 profile: no extension chain, fragmentation, jumbo,
    // neighbour discovery or router configuration. IPv4 semantics stay separate.
    fn validate_ipv6(
        &self,
        packet: &[u8],
        direction: PacketDirection,
        source: IpAddr,
        destination: IpAddr,
    ) -> Result<(), VpnError> {
        if ipv6_transport(packet, false)? {
            return self.validate_ipv6_error(packet, direction, source, destination);
        }
        let remote = if direction == PacketDirection::FromClient {
            destination
        } else {
            source
        };
        if self.destination_policy.allows(remote) {
            return Ok(());
        }
        match self.dns_service {
            Some(service) if service.permits_packet(packet, direction)? => Ok(()),
            _ => Err(VpnError::Permission),
        }
    }

    /// Scope validation, not proof that a packet was transmitted: host conntrack
    /// and the final endpoint still own flow/PMTU validation. Quotes may be shorter
    /// than the original packet; never synthesize missing bytes or a new lease.
    fn validate_ipv6_error(
        &self,
        packet: &[u8],
        direction: PacketDirection,
        source: IpAddr,
        destination: IpAddr,
    ) -> Result<(), VpnError> {
        let quoted = packet
            .get(48..)
            .ok_or(VpnError::Packet("missing ICMPv6 quote"))?;
        if quoted.len() < 40 || quoted[0] >> 4 != 6 {
            return Err(VpnError::Packet("incomplete IPv6 quote header"));
        }
        let original_len = 40 + usize::from(u16::from_be_bytes([quoted[4], quoted[5]]));
        if original_len > usize::from(self.mtu) || quoted.len() > original_len {
            return Err(VpnError::Packet(
                "ICMPv6 quote exceeds original packet or lease MTU",
            ));
        }
        ipv6_transport(quoted, true)?;
        let mut quoted_source = [0; 16];
        quoted_source.copy_from_slice(&quoted[8..24]);
        let quoted_source = IpAddr::V6(Ipv6Addr::from(quoted_source));
        let mut quoted_destination = [0; 16];
        quoted_destination.copy_from_slice(&quoted[24..40]);
        let quoted_destination = IpAddr::V6(Ipv6Addr::from(quoted_destination));
        let (client, remote, quoted_direction) = match direction {
            PacketDirection::ToClient => (
                quoted_source,
                quoted_destination,
                PacketDirection::FromClient,
            ),
            PacketDirection::FromClient => {
                (quoted_destination, quoted_source, PacketDirection::ToClient)
            }
        };
        if !self.contains_client(client) {
            return Err(VpnError::Permission);
        }
        if direction == PacketDirection::ToClient {
            // An intermediate router may use ULA or link-local addressing. This
            // exception admits only a validated control quote, never its data.
            let IpAddr::V6(router) = source else {
                return Err(VpnError::Permission);
            };
            if router.is_unspecified()
                || router.is_loopback()
                || router.is_multicast()
                || router.to_ipv4_mapped().is_some()
            {
                return Err(VpnError::Permission);
            }
        } else if destination != remote || !self.destination_policy.allows(destination) {
            // DNS-only permission still does not authorize outgoing ICMP access
            // to a private resolver; the existing capability is TCP/UDP port 53.
            return Err(VpnError::Permission);
        }
        if self.destination_policy.allows(remote) {
            return Ok(());
        }
        let Some(service) = self.dns_service else {
            return Err(VpnError::Permission);
        };
        service.validate()?;
        if !service.allows_resolver(remote) || !matches!(quoted[6], 6 | 17) {
            return Err(VpnError::Permission);
        }
        let source_port = u16::from_be_bytes([quoted[40], quoted[41]]);
        let destination_port = u16::from_be_bytes([quoted[42], quoted[43]]);
        if source_port == 0
            || destination_port == 0
            || match quoted_direction {
                PacketDirection::FromClient => destination_port != 53,
                PacketDirection::ToClient => source_port != 53,
            }
        {
            return Err(VpnError::Permission);
        }
        Ok(())
    }

    fn contains_client(&self, address: IpAddr) -> bool {
        address == IpAddr::V4(self.ipv4)
            || self.ipv6.is_some_and(|ipv6| address == IpAddr::V6(ipv6))
    }
}

/// Return true only for one of the supported ICMPv6 error forms. `quoted`
/// allows a bounded prefix of the declared original payload, not extensions or
/// an error quoting another error. All reads below follow explicit bounds.
fn ipv6_transport(packet: &[u8], quoted: bool) -> Result<bool, VpnError> {
    if packet.len() < 40 || packet[0] >> 4 != 6 {
        return Err(VpnError::Packet("incomplete IPv6 packet"));
    }
    let declared = usize::from(u16::from_be_bytes([packet[4], packet[5]]));
    let payload = &packet[40..];
    if declared == 0 || payload.len() > declared || (!quoted && payload.len() != declared) {
        return Err(VpnError::Packet("invalid IPv6 payload length or jumbogram"));
    }
    match packet[6] {
        6 => {
            if payload.len() < 20 {
                return Err(VpnError::Packet("incomplete IPv6 TCP header"));
            }
            let header = usize::from(payload[12] >> 4) * 4;
            if header < 20 || header > payload.len() || header > declared {
                return Err(VpnError::Packet("invalid IPv6 TCP data offset"));
            }
        }
        17 => {
            if payload.len() < 8
                || usize::from(u16::from_be_bytes([payload[4], payload[5]])) != declared
                || payload[6..8] == [0, 0]
            {
                return Err(VpnError::Packet("invalid IPv6 UDP length or zero checksum"));
            }
        }
        58 => {
            if payload.len() < 8 {
                return Err(VpnError::Packet("incomplete ICMPv6 header"));
            }
            match (payload[0], payload[1]) {
                (128 | 129, 0) => {}
                (1, 0..=7) | (2, 0) | (3, 0..=1) | (4, 0..=2) if !quoted => {
                    if payload[0] == 2
                        && u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]])
                            < 1280
                    {
                        return Err(VpnError::Packet("Packet Too Big MTU below IPv6 minimum"));
                    }
                    return Ok(true);
                }
                _ => {
                    return Err(VpnError::Packet(
                        "unsupported ICMPv6 type, code or nested error",
                    ));
                }
            }
        }
        _ => {
            return Err(VpnError::Packet(
                "unsupported IPv6 extension, fragment or upper-layer protocol",
            ));
        }
    }
    Ok(false)
}

fn usable_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let first = address.octets()[0];
            first != 0
                && first < 240
                && !address.is_loopback()
                && !address.is_multicast()
                && !address.is_broadcast()
                && !address.is_link_local()
        }
        IpAddr::V6(address) => {
            !address.is_unspecified()
                && !address.is_loopback()
                && !address.is_multicast()
                && !address.is_unicast_link_local()
                && address.to_ipv4_mapped().is_none()
        }
    }
}

/// A locally approved grant from the exit-node policy store, not peer metadata.
///
/// The application must re-read that store on policy changes and call `revoke`
/// on every affected live lease. Grants are per exact authenticated account and
/// device; group policy can issue/revoke these grants but is not evaluated here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExitNodeGrant {
    pub grant_id: String,
    pub account_public_key: String,
    pub device_id: String,
    pub expires_at_unix_seconds: u64,
    pub destination_policy: ExitDestinationPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_service: Option<DnsServiceCapability>,
}

/// Exit-node internet access does not implicitly grant access to its LAN.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitDestinationPolicy {
    #[default]
    InternetOnly,
    InternetAndPrivateNetworks,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketDirection {
    FromClient,
    ToClient,
}

/// One exact Provider session and one approved exit-node grant.
///
/// Every packet is checked against the lease's client addresses. A host must
/// allocate unique addresses across active leases and only route returned
/// packets to their owning lease. Closing/replacing a session never transfers
/// this admission to its successor.
/// The owner must also bind its Provider/account generation and revoke on
/// disconnect, logout, Provider replacement, or session closure.
#[derive(Debug)]
pub struct AdmittedVpnSession {
    session_id: String,
    grant: ExitNodeGrant,
    network: ExitNetwork,
    revoked: bool,
}

impl AdmittedVpnSession {
    pub fn admit(
        app_id: &str,
        session: &SessionRecord,
        authenticated_peer: &SessionPeerRecord,
        grant: ExitNodeGrant,
        network: ExitNetwork,
        now_unix_seconds: u64,
    ) -> Result<Self, VpnError> {
        network.validate()?;
        if session.owner_app != app_id
            || session.protocol != PROTOCOL
            || session.transport != SessionTransport::Datagram
            || session.status != SessionStatus::Open
            || session.id.is_empty()
            || authenticated_peer.session_id != session.id
        {
            return Err(VpnError::Session);
        }
        if grant.grant_id.is_empty()
            || grant.grant_id.len() > 256
            || !public_id(&grant.account_public_key)
            || !public_id(&grant.device_id)
            || grant.account_public_key != authenticated_peer.account_public_key
            || grant.device_id != authenticated_peer.device_id
        {
            return Err(VpnError::Permission);
        }
        if now_unix_seconds >= grant.expires_at_unix_seconds {
            return Err(VpnError::Revoked);
        }
        if grant.dns_service != network.dns_service {
            return Err(VpnError::Permission);
        }
        network.validate_destination_policy(grant.destination_policy)?;
        Ok(Self {
            session_id: session.id.clone(),
            grant,
            network,
            revoked: false,
        })
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn network(&self) -> &ExitNetwork {
        &self.network
    }

    /// The exact retained grant, including its original identity and expiry.
    /// This read-only view does not create or register Provider authority.
    pub fn grant(&self) -> &ExitNodeGrant {
        &self.grant
    }

    pub fn destination_policy(&self) -> ExitDestinationPolicy {
        self.grant.destination_policy
    }

    /// The client may request less access than the host granted. Selection never
    /// widens an admitted grant and cannot leave its negotiated DNS unreachable.
    pub fn restrict_to(&mut self, policy: ExitDestinationPolicy) -> Result<(), VpnError> {
        if (self.grant.destination_policy == ExitDestinationPolicy::InternetOnly
            && policy != ExitDestinationPolicy::InternetOnly)
            || self.network.validate_destination_policy(policy).is_err()
        {
            return Err(VpnError::Permission);
        }
        self.grant.destination_policy = policy;
        Ok(())
    }

    pub fn revoke(&mut self) {
        self.revoked = true;
    }

    /// Check this even while the packet stream is idle. Expiry must remove the
    /// platform route, not wait for a later packet to discover the expired grant.
    pub fn check_active(&self, now_unix_seconds: u64) -> Result<(), VpnError> {
        if self.revoked || now_unix_seconds >= self.grant.expires_at_unix_seconds {
            Err(VpnError::Revoked)
        } else {
            Ok(())
        }
    }

    /// Compare a fresh Provider-owned route without trusting session metadata.
    pub fn matches_peer(&self, peer: &SessionPeerRecord) -> bool {
        peer.session_id == self.session_id
            && peer.account_public_key == self.grant.account_public_key
            && peer.device_id == self.grant.device_id
    }

    /// Validate a TUN packet and encode it as one session datagram.
    pub fn encode(
        &self,
        packet: &[u8],
        direction: PacketDirection,
        now_unix_seconds: u64,
    ) -> Result<Vec<u8>, VpnError> {
        self.validate_packet(packet, direction, now_unix_seconds)?;
        let length = u16::try_from(packet.len()).map_err(|_| VpnError::Packet("too large"))?;
        let mut frame = Vec::with_capacity(HEADER_LEN + packet.len());
        frame.extend_from_slice(MAGIC);
        frame.extend_from_slice(&[1, 0]);
        frame.extend_from_slice(&length.to_be_bytes());
        frame.extend_from_slice(packet);
        Ok(frame)
    }

    /// Validate one received datagram without copying its IP packet.
    pub fn decode<'a>(
        &self,
        actual_session_id: &str,
        frame: &'a [u8],
        direction: PacketDirection,
        now_unix_seconds: u64,
    ) -> Result<&'a [u8], VpnError> {
        if actual_session_id != self.session_id {
            return Err(VpnError::Session);
        }
        if frame.len() < HEADER_LEN
            || frame.len() > HEADER_LEN + usize::from(self.network.mtu)
            || &frame[..4] != MAGIC
            || frame[4..6] != [1, 0]
        {
            return Err(VpnError::Packet("invalid framing or version"));
        }
        let length = usize::from(u16::from_be_bytes([frame[6], frame[7]]));
        if length != frame.len() - HEADER_LEN {
            return Err(VpnError::Packet("datagram length mismatch"));
        }
        let packet = &frame[HEADER_LEN..];
        self.validate_packet(packet, direction, now_unix_seconds)?;
        Ok(packet)
    }

    fn validate_packet(
        &self,
        packet: &[u8],
        direction: PacketDirection,
        now_unix_seconds: u64,
    ) -> Result<(), VpnError> {
        self.check_active(now_unix_seconds)?;
        self.network
            .validate_packet_policy(packet, direction, self.grant.destination_policy)
    }
}

impl ExitDestinationPolicy {
    pub fn allows(self, destination: IpAddr) -> bool {
        if !usable_address(destination) {
            return false;
        }
        if self == Self::InternetAndPrivateNetworks {
            return true;
        }
        match destination {
            IpAddr::V4(address) => {
                let [a, b, c, d] = address.octets();
                if a == 192 && b == 0 && c == 0 {
                    return matches!(d, 9 | 10);
                }
                !address.is_private()
                    && a != 0
                    && a < 224
                    && !(a == 100 && (64..=127).contains(&b))
                    && !(a == 198 && (18..=19).contains(&b))
                    && !address.is_documentation()
            }
            IpAddr::V6(address) => {
                !address.is_unique_local()
                    && (address.segments()[0] & 0xe000) == 0x2000
                    && !(address.segments()[0] == 0x2001 && address.segments()[1] == 0x0db8)
            }
        }
    }
}

fn public_id(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn packet_addresses(packet: &[u8]) -> Result<(IpAddr, IpAddr), VpnError> {
    match packet.first().map(|byte| byte >> 4) {
        Some(4) if packet.len() >= 20 => {
            let header_length = usize::from(packet[0] & 0x0f) * 4;
            let total_length = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
            if header_length < 20 || header_length > packet.len() || total_length != packet.len() {
                return Err(VpnError::Packet("invalid IPv4 length"));
            }
            validate_ipv4_options(&packet[20..header_length])?;
            Ok((
                Ipv4Addr::new(packet[12], packet[13], packet[14], packet[15]).into(),
                Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]).into(),
            ))
        }
        Some(6) if packet.len() >= 40 => {
            let payload_length = usize::from(u16::from_be_bytes([packet[4], packet[5]]));
            if payload_length + 40 != packet.len() {
                return Err(VpnError::Packet(
                    "invalid IPv6 length or unsupported jumbogram",
                ));
            }
            let mut source = [0; 16];
            source.copy_from_slice(&packet[8..24]);
            let mut destination = [0; 16];
            destination.copy_from_slice(&packet[24..40]);
            Ok((
                Ipv6Addr::from(source).into(),
                Ipv6Addr::from(destination).into(),
            ))
        }
        _ => Err(VpnError::Packet("not a complete IPv4 or IPv6 packet")),
    }
}

fn validate_ipv4_options(options: &[u8]) -> Result<(), VpnError> {
    let mut offset = 0;
    while offset < options.len() {
        let kind = options[offset];
        match kind {
            0 => break,
            1 => offset += 1,
            _ => {
                let length = usize::from(
                    *options
                        .get(offset + 1)
                        .ok_or(VpnError::Packet("incomplete IPv4 option"))?,
                );
                if length < 2 || length > options.len() - offset {
                    return Err(VpnError::Packet("invalid IPv4 option length"));
                }
                // RFC 791 source-route options can replace the destination. A
                // destination grant must not depend on host source-route settings.
                if matches!(kind, 131 | 137) {
                    return Err(VpnError::Permission);
                }
                offset += length;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Target;
    use std::collections::BTreeMap;

    fn network() -> ExitNetwork {
        ExitNetwork {
            mtu: 1280,
            ipv4: Ipv4Addr::new(100, 90, 0, 2),
            ipv6: None,
            dns: vec![Ipv4Addr::new(1, 1, 1, 1).into()],
            dns_service: None,
        }
    }

    fn fixture() -> (SessionRecord, SessionPeerRecord, ExitNodeGrant) {
        let peer = SessionPeerRecord {
            session_id: "session-one".into(),
            account_public_key: "ab".repeat(32),
            device_id: "cd".repeat(32),
            initiated_by_local: false,
        };
        let session = SessionRecord {
            id: peer.session_id.clone(),
            owner_app: "owned.network".into(),
            target: Target::Account {
                public_key: peer.account_public_key.clone(),
            },
            protocol: PROTOCOL.into(),
            transport: SessionTransport::Datagram,
            status: SessionStatus::Open,
            metadata: BTreeMap::new(),
            created_at: 1,
        };
        let grant = ExitNodeGrant {
            grant_id: "grant-one".into(),
            account_public_key: peer.account_public_key.clone(),
            device_id: peer.device_id.clone(),
            expires_at_unix_seconds: 500,
            destination_policy: ExitDestinationPolicy::InternetOnly,
            dns_service: None,
        };
        (session, peer, grant)
    }

    fn lease() -> AdmittedVpnSession {
        let (session, peer, grant) = fixture();
        AdmittedVpnSession::admit("owned.network", &session, &peer, grant, network(), 100).unwrap()
    }

    fn ipv4(source: [u8; 4], destination: [u8; 4]) -> Vec<u8> {
        let mut packet = vec![0; 24];
        packet[0] = 0x45;
        packet[2..4].copy_from_slice(&24u16.to_be_bytes());
        packet[8] = 64;
        packet[9] = 17;
        packet[12..16].copy_from_slice(&source);
        packet[16..20].copy_from_slice(&destination);
        packet[20..24].copy_from_slice(&[1, 2, 3, 4]);
        packet
    }

    #[test]
    fn admission_uses_provider_identity_not_untrusted_metadata() {
        let (mut session, mut peer, grant) = fixture();
        session.metadata.insert(
            "account_public_key".into(),
            grant.account_public_key.clone(),
        );
        peer.account_public_key = "ee".repeat(32);
        assert_eq!(
            AdmittedVpnSession::admit("owned.network", &session, &peer, grant, network(), 100)
                .unwrap_err(),
            VpnError::Permission,
        );
        let (mut session, peer, grant) = fixture();
        session.status = SessionStatus::Requested;
        assert_eq!(
            AdmittedVpnSession::admit("owned.network", &session, &peer, grant, network(), 100)
                .unwrap_err(),
            VpnError::Session,
        );
    }

    #[test]
    fn packets_are_bound_to_client_address_and_exact_datagram() {
        let lease = lease();
        let packet = ipv4([100, 90, 0, 2], [8, 8, 8, 8]);
        let frame = lease
            .encode(&packet, PacketDirection::FromClient, 101)
            .unwrap();
        assert_eq!(
            lease
                .decode("session-one", &frame, PacketDirection::FromClient, 101)
                .unwrap(),
            packet
        );
        assert!(
            lease
                .decode("session-two", &frame, PacketDirection::FromClient, 101)
                .is_err()
        );
        assert!(
            lease
                .decode("session-one", &frame, PacketDirection::ToClient, 101)
                .is_err()
        );
        let mut extra = frame.clone();
        extra.push(0);
        assert!(
            lease
                .decode("session-one", &extra, PacketDirection::FromClient, 101)
                .is_err()
        );
        assert!(
            lease
                .encode(
                    &ipv4([100, 90, 0, 3], [8, 8, 8, 8]),
                    PacketDirection::FromClient,
                    101
                )
                .is_err()
        );
        let reply = ipv4([8, 8, 8, 8], [100, 90, 0, 2]);
        assert!(lease.encode(&reply, PacketDirection::ToClient, 101).is_ok());
    }

    #[test]
    fn expiry_and_revocation_close_both_packet_directions() {
        let mut lease = lease();
        assert!(lease.matches_peer(&fixture().1));
        let mut replaced_peer = fixture().1;
        replaced_peer.device_id = "ef".repeat(32);
        assert!(!lease.matches_peer(&replaced_peer));
        assert_eq!(lease.check_active(500), Err(VpnError::Revoked));
        let packet = ipv4([100, 90, 0, 2], [8, 8, 8, 8]);
        let frame = lease
            .encode(&packet, PacketDirection::FromClient, 100)
            .unwrap();
        assert_eq!(
            lease.encode(&packet, PacketDirection::FromClient, 500),
            Err(VpnError::Revoked)
        );
        lease.revoke();
        assert_eq!(lease.check_active(101), Err(VpnError::Revoked));
        assert_eq!(
            lease.decode("session-one", &frame, PacketDirection::FromClient, 101),
            Err(VpnError::Revoked)
        );
        assert_eq!(
            lease.encode(&packet, PacketDirection::FromClient, 101),
            Err(VpnError::Revoked)
        );
    }

    #[test]
    fn ipv6_requires_negotiated_address_and_preserves_packet_bytes() {
        let client: Ipv6Addr = "fd90::2".parse().unwrap();
        let remote: Ipv6Addr = "2606:4700:4700::1111".parse().unwrap();
        let mut packet = vec![0; 48];
        packet[0] = 0x60;
        packet[4..6].copy_from_slice(&8u16.to_be_bytes());
        packet[6] = 17;
        packet[7] = 64;
        packet[40..42].copy_from_slice(&30000u16.to_be_bytes());
        packet[42..44].copy_from_slice(&443u16.to_be_bytes());
        packet[44..46].copy_from_slice(&8u16.to_be_bytes());
        packet[46..48].copy_from_slice(&1u16.to_be_bytes());
        packet[8..24].copy_from_slice(&client.octets());
        packet[24..40].copy_from_slice(&remote.octets());
        assert!(
            lease()
                .encode(&packet, PacketDirection::FromClient, 101)
                .is_err()
        );
        let (session, peer, grant) = fixture();
        let mut config = network();
        config.ipv6 = Some(client);
        let lease = AdmittedVpnSession::admit("owned.network", &session, &peer, grant, config, 100)
            .unwrap();
        let frame = lease
            .encode(&packet, PacketDirection::FromClient, 101)
            .unwrap();
        assert_eq!(
            lease
                .decode("session-one", &frame, PacketDirection::FromClient, 101)
                .unwrap(),
            packet
        );
        packet[5] = 7;
        assert!(
            lease
                .encode(&packet, PacketDirection::FromClient, 101)
                .is_err()
        );
        packet[5] = 8;
        packet[8..24].copy_from_slice(&remote.octets());
        packet[24..40].copy_from_slice(&client.octets());
        let reply = lease
            .encode(&packet, PacketDirection::ToClient, 101)
            .unwrap();
        assert_eq!(
            lease
                .decode("session-one", &reply, PacketDirection::ToClient, 101)
                .unwrap(),
            packet
        );
        packet[39] ^= 1;
        assert!(
            lease
                .encode(&packet, PacketDirection::ToClient, 101)
                .is_err()
        );
        packet[39] ^= 1;
        packet[8..24].copy_from_slice(&client.octets());
        packet[24..40].copy_from_slice(&"fd91::1".parse::<Ipv6Addr>().unwrap().octets());
        assert_eq!(
            lease.encode(&packet, PacketDirection::FromClient, 101),
            Err(VpnError::Permission)
        );
        packet[24..40].copy_from_slice(&remote.octets());
        packet[23] ^= 1;
        assert!(
            lease
                .encode(&packet, PacketDirection::FromClient, 101)
                .is_err()
        );
        packet[23] ^= 1;
        assert!(
            lease
                .encode(&packet[..39], PacketDirection::FromClient, 101)
                .is_err()
        );
        packet.resize(1281, 0);
        packet[4..6].copy_from_slice(&1241u16.to_be_bytes());
        assert!(
            lease
                .encode(&packet, PacketDirection::FromClient, 101)
                .is_err()
        );
    }

    #[test]
    fn dns_family_and_mtu_cannot_silently_fall_back() {
        let mut config = network();
        config.dns = vec!["2606:4700:4700::1111".parse().unwrap()];
        assert!(config.validate().is_err());
        config.dns.clear();
        assert!(config.validate().is_err());
        config = network();
        config.mtu = 1279;
        assert!(config.validate().is_err());
    }

    #[test]
    fn internet_grant_does_not_grant_the_exit_nodes_private_network() {
        let lease = lease();
        assert_eq!(
            lease.encode(
                &ipv4([100, 90, 0, 2], [192, 168, 1, 1]),
                PacketDirection::FromClient,
                101
            ),
            Err(VpnError::Permission),
        );
        let (session, peer, mut grant) = fixture();
        grant.destination_policy = ExitDestinationPolicy::InternetAndPrivateNetworks;
        let lease =
            AdmittedVpnSession::admit("owned.network", &session, &peer, grant, network(), 100)
                .unwrap();
        assert!(
            lease
                .encode(
                    &ipv4([100, 90, 0, 2], [192, 168, 1, 1]),
                    PacketDirection::FromClient,
                    101
                )
                .is_ok()
        );
        assert!(
            !ExitDestinationPolicy::InternetAndPrivateNetworks.allows(Ipv4Addr::LOCALHOST.into())
        );
    }

    #[test]
    fn selected_policy_cannot_expand_and_rejected_packet_does_not_revoke_lease() {
        let (session, peer, mut grant) = fixture();
        grant.destination_policy = ExitDestinationPolicy::InternetAndPrivateNetworks;
        let mut lease =
            AdmittedVpnSession::admit("owned.network", &session, &peer, grant, network(), 100)
                .unwrap();
        lease
            .restrict_to(ExitDestinationPolicy::InternetOnly)
            .unwrap();
        assert_eq!(
            lease.destination_policy(),
            ExitDestinationPolicy::InternetOnly
        );
        assert_eq!(
            lease.restrict_to(ExitDestinationPolicy::InternetAndPrivateNetworks),
            Err(VpnError::Permission)
        );
        assert_eq!(
            lease.encode(
                &ipv4([100, 90, 0, 2], [192, 168, 1, 1]),
                PacketDirection::FromClient,
                101
            ),
            Err(VpnError::Permission)
        );
        assert!(
            lease
                .encode(
                    &ipv4([100, 90, 0, 2], [8, 8, 8, 8]),
                    PacketDirection::FromClient,
                    101
                )
                .is_ok()
        );
    }

    #[test]
    fn private_dns_requires_private_access_even_when_narrowing() {
        let (session, peer, mut grant) = fixture();
        let mut config = network();
        config.dns = vec!["192.168.1.1".parse().unwrap()];
        assert_eq!(
            AdmittedVpnSession::admit(
                "owned.network",
                &session,
                &peer,
                grant.clone(),
                config.clone(),
                100
            )
            .unwrap_err(),
            VpnError::Permission
        );
        grant.destination_policy = ExitDestinationPolicy::InternetAndPrivateNetworks;
        let mut lease =
            AdmittedVpnSession::admit("owned.network", &session, &peer, grant, config, 100)
                .unwrap();
        assert_eq!(
            lease.restrict_to(ExitDestinationPolicy::InternetOnly),
            Err(VpnError::Permission)
        );
        assert_eq!(
            lease.destination_policy(),
            ExitDestinationPolicy::InternetAndPrivateNetworks
        );
    }

    #[test]
    fn source_routing_is_a_policy_drop_but_other_options_remain_usable() {
        let lease = lease();
        let mut packet = ipv4([100, 90, 0, 2], [8, 8, 8, 8]);
        packet.splice(20..20, [1, 7, 3, 4]);
        packet[0] = 0x46;
        packet[2..4].copy_from_slice(&28u16.to_be_bytes());
        assert!(
            lease
                .encode(&packet, PacketDirection::FromClient, 101)
                .is_ok()
        );
        for option in [131, 137] {
            packet[21] = option;
            assert_eq!(
                lease.encode(&packet, PacketDirection::FromClient, 101),
                Err(VpnError::Permission)
            );
        }
        packet[21] = 7;
        packet[22] = 0;
        assert!(matches!(
            lease.encode(&packet, PacketDirection::FromClient, 101),
            Err(VpnError::Packet(_))
        ));
        assert!(
            lease
                .encode(
                    &ipv4([100, 90, 0, 2], [8, 8, 8, 8]),
                    PacketDirection::FromClient,
                    101
                )
                .is_ok()
        );
    }
    #[test]
    fn dns_offer_requires_exact_local_grant_and_narrowing_retains_only_dns() {
        let (session, peer, mut grant) = fixture();
        let mut config = network();
        config.dns = vec!["192.168.1.1".parse().unwrap()];
        config.dns_service = Some(DnsServiceCapability {
            mode: Default::default(),
            resolver_addresses: config.dns.clone(),
        });
        assert_eq!(
            AdmittedVpnSession::admit(
                "owned.network",
                &session,
                &peer,
                grant.clone(),
                config.clone(),
                100
            )
            .unwrap_err(),
            VpnError::Permission
        );
        grant.dns_service = Some(DnsServiceCapability {
            mode: Default::default(),
            resolver_addresses: vec!["192.168.1.2".parse().unwrap()],
        });
        assert_eq!(
            AdmittedVpnSession::admit(
                "owned.network",
                &session,
                &peer,
                grant.clone(),
                config.clone(),
                100
            )
            .unwrap_err(),
            VpnError::Permission
        );
        grant.dns_service = config.dns_service.clone();
        grant.destination_policy = ExitDestinationPolicy::InternetAndPrivateNetworks;
        let mut lease =
            AdmittedVpnSession::admit("owned.network", &session, &peer, grant, config, 100)
                .unwrap();
        lease
            .restrict_to(ExitDestinationPolicy::InternetOnly)
            .unwrap();
        assert_eq!(
            lease.destination_policy(),
            ExitDestinationPolicy::InternetOnly
        );
        assert_eq!(
            lease.encode(
                &ipv4([100, 90, 0, 2], [192, 168, 1, 2]),
                PacketDirection::FromClient,
                101
            ),
            Err(VpnError::Permission)
        );
    }

    fn ipv6_test_packet(source: &str, destination: &str, next: u8, size: usize) -> Vec<u8> {
        let mut packet = vec![0; size];
        packet[0] = 0x60;
        packet[6] = next;
        packet[7] = 64;
        packet[4..6].copy_from_slice(&((size - 40) as u16).to_be_bytes());
        packet[8..24].copy_from_slice(&source.parse::<Ipv6Addr>().unwrap().octets());
        packet[24..40].copy_from_slice(&destination.parse::<Ipv6Addr>().unwrap().octets());
        match next {
            6 => {
                packet[40..42].copy_from_slice(&30000u16.to_be_bytes());
                packet[42..44].copy_from_slice(&443u16.to_be_bytes());
                packet[52] = 0x50;
            }
            17 => {
                packet[40..42].copy_from_slice(&30000u16.to_be_bytes());
                packet[42..44].copy_from_slice(&443u16.to_be_bytes());
                packet[44..46].copy_from_slice(&((size - 40) as u16).to_be_bytes());
                packet[47] = 1;
            }
            58 => packet[40] = 128,
            _ => {}
        }
        packet
    }
    fn ipv6_test_network() -> ExitNetwork {
        let mut config = network();
        config.ipv6 = Some("fd90::2".parse().unwrap());
        config.mtu = 1500;
        config
    }
    fn ipv6_test_error(quote: &[u8], kind: u8) -> Vec<u8> {
        let mut packet = ipv6_test_packet("fe80::1", "fd90::2", 58, 48 + quote.len());
        packet[40] = kind;
        packet[44..48].copy_from_slice(&1280u32.to_be_bytes());
        packet[48..].copy_from_slice(quote);
        packet
    }

    #[test]
    fn ipv6_bounded_transport_profile_rejects_extensions_and_malformed_headers() {
        let config = ipv6_test_network();
        for (protocol, size) in [(6, 60), (17, 48), (58, 48)] {
            let outgoing = ipv6_test_packet("fd90::2", "2606:4700:4700::1111", protocol, size);
            assert!(
                config
                    .validate_packet_policy(
                        &outgoing,
                        PacketDirection::FromClient,
                        ExitDestinationPolicy::InternetOnly
                    )
                    .is_ok()
            );
            let incoming = ipv6_test_packet("2606:4700:4700::1111", "fd90::2", protocol, size);
            assert!(
                config
                    .validate_packet_policy(
                        &incoming,
                        PacketDirection::ToClient,
                        ExitDestinationPolicy::InternetOnly
                    )
                    .is_ok()
            );
        }
        let original = ipv6_test_packet("fd90::2", "2606:4700:4700::1111", 17, 48);
        for next in [0, 43, 44, 50, 51, 60, 59, 132] {
            let mut packet = original.clone();
            packet[6] = next;
            assert!(
                config
                    .validate_packet_policy(
                        &packet,
                        PacketDirection::FromClient,
                        ExitDestinationPolicy::InternetOnly
                    )
                    .is_err()
            );
        }
        let mut packet = original.clone();
        packet[46..48].fill(0);
        assert!(
            config
                .validate_packet_policy(
                    &packet,
                    PacketDirection::FromClient,
                    ExitDestinationPolicy::InternetOnly
                )
                .is_err()
        );
        let mut packet = original;
        packet[44..46].copy_from_slice(&9u16.to_be_bytes());
        assert!(
            config
                .validate_packet_policy(
                    &packet,
                    PacketDirection::FromClient,
                    ExitDestinationPolicy::InternetOnly
                )
                .is_err()
        );
        let mut packet = ipv6_test_packet("fd90::2", "2606:4700:4700::1111", 6, 60);
        packet[52] = 0x60;
        assert!(
            config
                .validate_packet_policy(
                    &packet,
                    PacketDirection::FromClient,
                    ExitDestinationPolicy::InternetOnly
                )
                .is_err()
        );
        for kind in [133, 134, 135, 136, 137] {
            let mut packet = ipv6_test_packet("2606:4700:4700::1111", "fd90::2", 58, 48);
            packet[40] = kind;
            assert!(
                config
                    .validate_packet_policy(
                        &packet,
                        PacketDirection::ToClient,
                        ExitDestinationPolicy::InternetOnly
                    )
                    .is_err()
            );
        }
    }

    #[test]
    fn ipv6_error_quotes_bind_original_lease_and_destination_without_complete_payload() {
        let config = ipv6_test_network();
        let original = ipv6_test_packet("fd90::2", "2606:4700:4700::1111", 17, 1400);
        for kind in 1..=4 {
            let error = ipv6_test_error(&original[..64], kind);
            assert!(
                config
                    .validate_packet_policy(
                        &error,
                        PacketDirection::ToClient,
                        ExitDestinationPolicy::InternetOnly
                    )
                    .is_ok()
            );
        }
        let good = ipv6_test_error(&original[..64], 2);
        let mut wrong = good.clone();
        wrong[48 + 23] ^= 1;
        assert!(
            config
                .validate_packet_policy(
                    &wrong,
                    PacketDirection::ToClient,
                    ExitDestinationPolicy::InternetOnly
                )
                .is_err()
        );
        let mut wrong = good.clone();
        wrong[48 + 24..48 + 40].copy_from_slice(&"fd91::1".parse::<Ipv6Addr>().unwrap().octets());
        assert_eq!(
            config.validate_packet_policy(
                &wrong,
                PacketDirection::ToClient,
                ExitDestinationPolicy::InternetOnly
            ),
            Err(VpnError::Permission)
        );
        let mut wrong = good.clone();
        wrong[48 + 6] = 44;
        assert!(
            config
                .validate_packet_policy(
                    &wrong,
                    PacketDirection::ToClient,
                    ExitDestinationPolicy::InternetOnly
                )
                .is_err()
        );
        let mut wrong = good.clone();
        wrong[44..48].copy_from_slice(&1279u32.to_be_bytes());
        assert!(
            config
                .validate_packet_policy(
                    &wrong,
                    PacketDirection::ToClient,
                    ExitDestinationPolicy::InternetOnly
                )
                .is_err()
        );
        let wrong = ipv6_test_error(&original[..47], 2);
        assert!(
            config
                .validate_packet_policy(
                    &wrong,
                    PacketDirection::ToClient,
                    ExitDestinationPolicy::InternetOnly
                )
                .is_err()
        );
        let wrong = ipv6_test_error(&good, 2);
        assert!(
            config
                .validate_packet_policy(
                    &wrong,
                    PacketDirection::ToClient,
                    ExitDestinationPolicy::InternetOnly
                )
                .is_err()
        );
        let private_data = ipv6_test_packet("fd91::1", "fd90::2", 17, 48);
        assert_eq!(
            config.validate_packet_policy(
                &private_data,
                PacketDirection::ToClient,
                ExitDestinationPolicy::InternetOnly
            ),
            Err(VpnError::Permission)
        );
    }

    #[test]
    fn ipv6_dns_only_quote_exception_does_not_authorize_private_data() {
        let mut config = ipv6_test_network();
        config.dns = vec!["fd91::53".parse().unwrap()];
        config.dns_service = Some(DnsServiceCapability {
            mode: Default::default(),
            resolver_addresses: config.dns.clone(),
        });
        config
            .validate_destination_policy(ExitDestinationPolicy::InternetOnly)
            .unwrap();
        let mut query = ipv6_test_packet("fd90::2", "fd91::53", 17, 1400);
        query[42..44].copy_from_slice(&53u16.to_be_bytes());
        assert!(
            config
                .validate_packet_policy(
                    &query,
                    PacketDirection::FromClient,
                    ExitDestinationPolicy::InternetOnly
                )
                .is_ok()
        );
        let control = ipv6_test_error(&query[..64], 2);
        assert!(
            config
                .validate_packet_policy(
                    &control,
                    PacketDirection::ToClient,
                    ExitDestinationPolicy::InternetOnly
                )
                .is_ok()
        );
        query[42..44].copy_from_slice(&443u16.to_be_bytes());
        assert_eq!(
            config.validate_packet_policy(
                &query,
                PacketDirection::FromClient,
                ExitDestinationPolicy::InternetOnly
            ),
            Err(VpnError::Permission)
        );
        let control = ipv6_test_error(&query[..64], 2);
        assert_eq!(
            config.validate_packet_policy(
                &control,
                PacketDirection::ToClient,
                ExitDestinationPolicy::InternetOnly
            ),
            Err(VpnError::Permission)
        );
        let mut reply = ipv6_test_packet("fd91::53", "fd90::2", 17, 48);
        reply[40..42].copy_from_slice(&53u16.to_be_bytes());
        assert!(
            config
                .validate_packet_policy(
                    &reply,
                    PacketDirection::ToClient,
                    ExitDestinationPolicy::InternetOnly
                )
                .is_ok()
        );
        reply[40..42].copy_from_slice(&443u16.to_be_bytes());
        assert_eq!(
            config.validate_packet_policy(
                &reply,
                PacketDirection::ToClient,
                ExitDestinationPolicy::InternetOnly
            ),
            Err(VpnError::Permission)
        );
        let outgoing_error = ipv6_test_packet("fd90::2", "fd91::53", 58, 48);
        assert_eq!(
            config.validate_packet_policy(
                &outgoing_error,
                PacketDirection::FromClient,
                ExitDestinationPolicy::InternetOnly
            ),
            Err(VpnError::Permission)
        );
    }
}
