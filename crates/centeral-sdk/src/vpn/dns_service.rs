//! A DNS-only service capability, separate from general private-network access.
#![forbid(unsafe_code)]

use super::{PacketDirection, VpnError, packet_addresses, usable_address};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DnsServiceMode {
    #[default]
    Direct,
    AndroidSystemProxy,
}

impl DnsServiceMode {
    fn direct(&self) -> bool {
        *self == Self::Direct
    }
}

/// Explicit local approval for the exit's selected resolver addresses.
///
/// The only allowed service is TCP/UDP port 53. This is a packet scope, not DNS
/// message inspection or connection tracking. The host must obtain these exact
/// addresses from its selected OS resolver policy in direct mode. The explicitly
/// negotiated Android proxy instead names one tunnel-local service endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DnsServiceCapability {
    #[serde(default, skip_serializing_if = "DnsServiceMode::direct")]
    pub mode: DnsServiceMode,
    pub resolver_addresses: Vec<IpAddr>,
}

impl DnsServiceCapability {
    pub fn android_system_proxy(endpoint: std::net::Ipv4Addr) -> Self {
        Self {
            mode: DnsServiceMode::AndroidSystemProxy,
            resolver_addresses: vec![endpoint.into()],
        }
    }

    pub fn is_system_proxy(&self) -> bool {
        self.mode == DnsServiceMode::AndroidSystemProxy
    }

    pub fn validate(&self) -> Result<(), VpnError> {
        if self.resolver_addresses.is_empty() || self.resolver_addresses.len() > 4 {
            return Err(VpnError::Configuration(
                "one to four DNS service addresses are required",
            ));
        }
        if self.is_system_proxy()
            && !matches!(self.resolver_addresses.as_slice(), [IpAddr::V4(a)] if a.is_private() || (a.octets()[0] == 100 && (64..=127).contains(&a.octets()[1])))
        {
            return Err(VpnError::Configuration(
                "one private IPv4 system DNS proxy endpoint is required",
            ));
        }
        for (index, address) in self.resolver_addresses.iter().enumerate() {
            if !dns_service_address(*address) || self.resolver_addresses[..index].contains(address)
            {
                return Err(VpnError::Configuration(
                    "DNS service address is unsupported or duplicated",
                ));
            }
        }
        Ok(())
    }

    pub fn allows_resolver(&self, address: IpAddr) -> bool {
        dns_service_address(address) && self.resolver_addresses.contains(&address)
    }

    /// A proxy session cannot send plaintext DNS through the ordinary Internet socket path.
    pub(super) fn validate_proxy_packet(
        &self,
        packet: &[u8],
        direction: PacketDirection,
        remote: IpAddr,
    ) -> Result<(), VpnError> {
        if self.allows_resolver(remote) {
            return if self.permits_packet(packet, direction)? {
                Ok(())
            } else {
                Err(VpnError::Permission)
            };
        }
        if matches!(packet[9], 6 | 17) && !super::ExitDestinationPolicy::InternetOnly.allows(remote)
        {
            return Err(VpnError::Permission);
        }
        if matches!(packet[9], 6 | 17) {
            let (_, segment, _) = complete_transport(packet).ok_or(VpnError::Permission)?;
            let port = match direction {
                PacketDirection::FromClient => 2,
                PacketDirection::ToClient => 0,
            };
            let value = segment.get(port..port + 2).ok_or(VpnError::Permission)?;
            if value == [0, 53] {
                return Err(VpnError::Permission);
            }
        }
        Ok(())
    }

    /// Check an exception without guessing ports from a fragment or extension.
    /// All IPv4 fragments and IPv6 extension headers are outside this capability.
    /// In particular, a first fragment containing port 53 cannot admit its tail.
    pub fn permits_packet(
        &self,
        packet: &[u8],
        direction: PacketDirection,
    ) -> Result<bool, VpnError> {
        self.validate()?;
        let (source, destination) = packet_addresses(packet)?;
        let resolver = match direction {
            PacketDirection::FromClient => destination,
            PacketDirection::ToClient => source,
        };
        if !self.allows_resolver(resolver) {
            return Ok(false);
        }
        let Some((protocol, transport, ipv6)) = complete_transport(packet) else {
            return Ok(false);
        };
        let required_header = match protocol {
            6 => 20,
            17 => 8,
            _ => return Ok(false),
        };
        if transport.len() < required_header {
            return Ok(false);
        }
        let source_port = u16::from_be_bytes([transport[0], transport[1]]);
        let destination_port = u16::from_be_bytes([transport[2], transport[3]]);
        if source_port == 0 || destination_port == 0 {
            return Ok(false);
        }
        if match direction {
            PacketDirection::FromClient => destination_port != 53,
            PacketDirection::ToClient => source_port != 53,
        } {
            return Ok(false);
        }
        match protocol {
            17 => {
                let udp_length = usize::from(u16::from_be_bytes([transport[4], transport[5]]));
                if udp_length != transport.len() || (ipv6 && transport[6..8] == [0, 0]) {
                    return Ok(false);
                }
            }
            6 => {
                let tcp_header = usize::from(transport[12] >> 4) * 4;
                if tcp_header < 20 || tcp_header > transport.len() {
                    return Ok(false);
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

pub(super) fn dns_service_address(address: IpAddr) -> bool {
    usable_address(address)
        && match address {
            IpAddr::V4(address) => {
                let [first, _, _, _] = address.octets();
                first != 0 && first < 224
            }
            IpAddr::V6(_) => true,
        }
}

// packet_addresses has already validated the complete outer packet and IPv4
// options, including rejecting source-route options before any DNS exception.
fn complete_transport(packet: &[u8]) -> Option<(u8, &[u8], bool)> {
    match packet.first()? >> 4 {
        4 => {
            let fragments = u16::from_be_bytes([packet[6], packet[7]]);
            if fragments & 0x3fff != 0 || fragments & 0x8000 != 0 {
                return None;
            }
            let offset = usize::from(packet[0] & 15) * 4;
            Some((packet[9], &packet[offset..], false))
        }
        6 => Some((packet[6], &packet[40..], true)),
        _ => None,
    }
}

/// Existing addressed ICMP control traffic is not a DNS grant. Keep that legacy
/// path separate so an exact DNS restriction does not remove router PMTU errors.
pub(super) fn legacy_icmp_control(packet: &[u8]) -> bool {
    match packet.first().map(|byte| byte >> 4) {
        Some(4) => packet.get(9) == Some(&1),
        Some(6) => packet.get(6) == Some(&58),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ExitDestinationPolicy, ExitNetwork};
    use super::*;
    use std::net::Ipv4Addr;
    fn capability() -> DnsServiceCapability {
        DnsServiceCapability {
            mode: Default::default(),
            resolver_addresses: vec![Ipv4Addr::new(192, 168, 1, 1).into()],
        }
    }
    fn network() -> ExitNetwork {
        ExitNetwork {
            mtu: 1280,
            ipv4: Ipv4Addr::new(100, 90, 0, 2),
            ipv6: None,
            dns: capability().resolver_addresses,
            dns_service: Some(capability()),
        }
    }
    fn packet(protocol: u8, reply: bool) -> Vec<u8> {
        let length = if protocol == 6 { 40 } else { 28 };
        let mut p = vec![0; length];
        p[0] = 0x45;
        p[2..4].copy_from_slice(&(length as u16).to_be_bytes());
        p[9] = protocol;
        let (source, destination) = if reply {
            ([192, 168, 1, 1], [100, 90, 0, 2])
        } else {
            ([100, 90, 0, 2], [192, 168, 1, 1])
        };
        p[12..16].copy_from_slice(&source);
        p[16..20].copy_from_slice(&destination);
        let (sport, dport): (u16, u16) = if reply { (53, 30001) } else { (30001, 53) };
        p[20..22].copy_from_slice(&sport.to_be_bytes());
        p[22..24].copy_from_slice(&dport.to_be_bytes());
        if protocol == 6 {
            p[32] = 0x50;
        } else {
            p[24..26].copy_from_slice(&8u16.to_be_bytes());
        }
        p
    }
    #[test]
    fn proxy_scope_accepts_original_endpoint_and_denies_alternate_plain_dns() {
        let mut offer = network();
        offer.dns_service = Some(DnsServiceCapability::android_system_proxy(Ipv4Addr::new(
            192, 168, 1, 1,
        )));
        for protocol in [6, 17] {
            for reply in [false, true] {
                let direction = if reply {
                    PacketDirection::ToClient
                } else {
                    PacketDirection::FromClient
                };
                let mut bytes = packet(protocol, reply);
                let check = |bytes: &[u8]| {
                    offer.validate_packet_policy(
                        bytes,
                        direction,
                        ExitDestinationPolicy::InternetOnly,
                    )
                };
                assert_eq!(check(&bytes), Ok(()));
                let remote = if reply { 12 } else { 16 };
                bytes[remote..remote + 4].copy_from_slice(&[8, 8, 8, 8]);
                assert_eq!(check(&bytes), Err(VpnError::Permission));
                let port = if reply { 20 } else { 22 };
                bytes[port..port + 2].copy_from_slice(&443u16.to_be_bytes());
                assert_eq!(check(&bytes), Ok(()));
                bytes[remote..remote + 4].copy_from_slice(&[192, 168, 1, 2]);
                assert_eq!(check(&bytes), Err(VpnError::Permission));
            }
        }
        assert!(
            DnsServiceCapability::android_system_proxy(Ipv4Addr::new(1, 1, 1, 1))
                .validate()
                .is_err()
        );
    }
    #[test]
    fn exact_resolver_tcp_and_udp_are_bidirectional_without_private_network_access() {
        for protocol in [6, 17] {
            for reply in [false, true] {
                let direction = if reply {
                    PacketDirection::ToClient
                } else {
                    PacketDirection::FromClient
                };
                assert!(
                    network()
                        .validate_packet_policy(
                            &packet(protocol, reply),
                            direction,
                            ExitDestinationPolicy::InternetOnly
                        )
                        .is_ok()
                );
            }
        }
        assert!(!ExitDestinationPolicy::InternetOnly.allows(capability().resolver_addresses[0]));
    }
    #[test]
    fn other_ports_and_other_private_resolvers_do_not_receive_the_exception() {
        for reply in [false, true] {
            let direction = if reply {
                PacketDirection::ToClient
            } else {
                PacketDirection::FromClient
            };
            let mut p = packet(17, reply);
            let port = if reply { 20 } else { 22 };
            p[port..port + 2].copy_from_slice(&443u16.to_be_bytes());
            assert_eq!(
                network().validate_packet_policy(
                    &p,
                    direction,
                    ExitDestinationPolicy::InternetOnly
                ),
                Err(VpnError::Permission)
            );
        }
        let mut p = packet(17, false);
        p[19] = 2;
        assert_eq!(
            network().validate_packet_policy(
                &p,
                PacketDirection::FromClient,
                ExitDestinationPolicy::InternetOnly
            ),
            Err(VpnError::Permission)
        );
    }
    #[test]
    fn ipv4_first_tail_and_reserved_fragments_are_not_dns_permissions_but_df_is() {
        for flags in [0x2000u16, 1, 0x8000] {
            for reply in [false, true] {
                let mut p = packet(17, reply);
                p[6..8].copy_from_slice(&flags.to_be_bytes());
                assert!(
                    !capability()
                        .permits_packet(
                            &p,
                            if reply {
                                PacketDirection::ToClient
                            } else {
                                PacketDirection::FromClient
                            }
                        )
                        .unwrap()
                );
            }
        }
        let mut p = packet(17, false);
        p[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
        assert!(
            capability()
                .permits_packet(&p, PacketDirection::FromClient)
                .unwrap()
        );
    }
    #[test]
    fn truncated_udp_length_and_tcp_header_are_rejected() {
        let mut p = packet(17, false);
        p[25] = 9;
        assert!(
            !capability()
                .permits_packet(&p, PacketDirection::FromClient)
                .unwrap()
        );
        let mut p = packet(6, false);
        p[32] = 0x40;
        assert!(
            !capability()
                .permits_packet(&p, PacketDirection::FromClient)
                .unwrap()
        );
        p[32] = 0xf0;
        assert!(
            !capability()
                .permits_packet(&p, PacketDirection::FromClient)
                .unwrap()
        );
        let mut p = packet(17, false);
        p.truncate(24);
        p[3] = 24;
        assert!(
            !capability()
                .permits_packet(&p, PacketDirection::FromClient)
                .unwrap()
        );
    }
    #[test]
    fn udp_zero_ports_and_ipv6_extensions_are_not_dns_permissions() {
        let mut p = packet(17, false);
        p[20..22].fill(0);
        assert!(
            !capability()
                .permits_packet(&p, PacketDirection::FromClient)
                .unwrap()
        );
        let resolver: IpAddr = "fd01::53".parse().unwrap();
        let client: std::net::Ipv6Addr = "fd02::2".parse().unwrap();
        let cap = DnsServiceCapability {
            mode: Default::default(),
            resolver_addresses: vec![resolver],
        };
        let mut p = vec![0; 48];
        p[0] = 0x60;
        p[5] = 8;
        p[6] = 17;
        p[8..24].copy_from_slice(&client.octets());
        if let IpAddr::V6(ip) = resolver {
            p[24..40].copy_from_slice(&ip.octets());
        }
        p[40..42].copy_from_slice(&30001u16.to_be_bytes());
        p[43] = 53;
        p[45] = 8;
        p[47] = 1;
        assert!(cap.permits_packet(&p, PacketDirection::FromClient).unwrap());
        p[47] = 0;
        assert!(!cap.permits_packet(&p, PacketDirection::FromClient).unwrap());
        p[47] = 1;
        for header in [0, 43, 44, 50, 51, 60] {
            p[6] = header;
            assert!(!cap.permits_packet(&p, PacketDirection::FromClient).unwrap());
        }
    }
    #[test]
    fn public_packets_and_legacy_private_gateway_icmp_remain_unchanged() {
        let mut p = packet(6, false);
        p[16..20].copy_from_slice(&[8, 8, 8, 8]);
        p[22..24].copy_from_slice(&443u16.to_be_bytes());
        assert!(
            network()
                .validate_packet_policy(
                    &p,
                    PacketDirection::FromClient,
                    ExitDestinationPolicy::InternetOnly
                )
                .is_ok()
        );
        for gateway in [[192, 168, 1, 1], [192, 168, 1, 254]] {
            let mut p = packet(1, true);
            p[12..16].copy_from_slice(&gateway);
            p[20] = 3;
            p[21] = 4;
            assert!(
                network()
                    .validate_packet_policy(
                        &p,
                        PacketDirection::ToClient,
                        ExitDestinationPolicy::InternetOnly
                    )
                    .is_ok()
            );
            assert!(
                !capability()
                    .permits_packet(&p, PacketDirection::ToClient)
                    .unwrap()
            );
        }
    }
    #[test]
    fn exact_lease_addresses_and_source_route_rejection_still_apply() {
        let mut p = packet(17, false);
        p[15] = 3;
        assert!(
            network()
                .validate_packet_policy(
                    &p,
                    PacketDirection::FromClient,
                    ExitDestinationPolicy::InternetOnly
                )
                .is_err()
        );
        let mut p = packet(17, false);
        p.splice(20..20, [131, 3, 4, 0]);
        p[0] = 0x46;
        p[3] = 32;
        assert_eq!(
            capability().permits_packet(&p, PacketDirection::FromClient),
            Err(VpnError::Permission)
        );
    }
    #[test]
    fn resolver_configuration_is_bounded_exact_and_never_implicit() {
        let mut n = network();
        assert!(
            n.validate_destination_policy(ExitDestinationPolicy::InternetOnly)
                .is_ok()
        );
        n.dns_service = None;
        assert_eq!(
            n.validate_destination_policy(ExitDestinationPolicy::InternetOnly),
            Err(VpnError::Permission)
        );
        n.dns_service = Some(capability());
        n.dns[0] = "192.168.1.2".parse().unwrap();
        assert!(n.validate().is_err());
        for ip in [
            "0.1.2.3",
            "127.0.0.1",
            "169.254.1.1",
            "224.0.0.1",
            "240.1.2.3",
            "::1",
            "ff02::1",
            "fe80::1",
        ] {
            assert!(
                DnsServiceCapability {
                    mode: Default::default(),
                    resolver_addresses: vec![ip.parse().unwrap()]
                }
                .validate()
                .is_err()
            );
        }
        assert!(
            DnsServiceCapability {
                mode: Default::default(),
                resolver_addresses: vec![]
            }
            .validate()
            .is_err()
        );
        assert!(
            DnsServiceCapability {
                mode: Default::default(),
                resolver_addresses: vec!["192.168.1.1".parse().unwrap(); 2]
            }
            .validate()
            .is_err()
        );
    }
    #[test]
    fn general_policy_alignment_keeps_public_anycast_and_reserved_exclusions() {
        for policy in [
            ExitDestinationPolicy::InternetOnly,
            ExitDestinationPolicy::InternetAndPrivateNetworks,
        ] {
            assert!(!policy.allows("0.1.2.3".parse().unwrap()));
            assert!(!policy.allows("240.1.2.3".parse().unwrap()));
        }
        assert!(!ExitDestinationPolicy::InternetOnly.allows("192.0.0.8".parse().unwrap()));
        for ip in ["192.0.0.9", "192.0.0.10"] {
            assert!(ExitDestinationPolicy::InternetOnly.allows(ip.parse().unwrap()));
        }
    }
}
