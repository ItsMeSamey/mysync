//! Private candidate: ranked authenticated IPv4 route hints.
//!
//! All APIs are crate-private (VISIBILITY_POLICY internal helpers); existing
//! public constructors/signatures remain unchanged. An OS interface/netmask
//! match is routing evidence, not proof of physical LAN locality: VPN/TUN and
//! policy routes can also match. Only the caller's successful encrypted stream
//! establishment may commit selected-candidate provenance.
//!
//! IPv6 link-local scope, IPv6 address exchange and mDNS are deliberately not
//! added here. Unknown/missing interface data never turns a private IP or a
//! shared public address into subnet evidence. This is candidate selection,
//! not a discovery rewrite or throughput/latency acceptance threshold.

use crate::messages::Ipv4Peer;
use libudx::{IpFamily, NetworkInterface};
use std::net::{IpAddr, Ipv4Addr};

// Engineering defaults bounding additional connection setup work. These are
// not performance acceptance targets and do not replace normal route timeouts.
pub(crate) const MAX_CANDIDATES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SubnetEvidence {
    pub(crate) local_address: Ipv4Addr,
    pub(crate) netmask: Ipv4Addr,
    pub(crate) prefix_len: u8,
    pub(crate) interface_index: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RankedCandidate {
    pub(crate) address: Ipv4Peer,
    pub(crate) subnet: Option<SubnetEvidence>,
}

fn ordinary_unicast(address: Ipv4Addr) -> bool {
    let first = address.octets()[0];
    first != 0 && first < 224 && !address.is_loopback()
}

fn prefix_len(mask: Ipv4Addr) -> Option<u8> {
    let value = u32::from(mask);
    let prefix = value.leading_ones();
    if prefix == 0 {
        return None;
    } // /0 does not establish a local subnet.
    let expected = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
    (value == expected).then_some(prefix as u8)
}

fn subnet_evidence(remote: Ipv4Addr, interface: &NetworkInterface) -> Option<SubnetEvidence> {
    if interface.internal || interface.family != IpFamily::Ipv4 {
        return None;
    }
    let (IpAddr::V4(local), IpAddr::V4(mask)) = (interface.address, interface.netmask) else {
        return None;
    };
    if !ordinary_unicast(local) {
        return None;
    }
    let prefix = prefix_len(mask)?;
    let mask_bits = u32::from(mask);
    let remote_bits = u32::from(remote);
    let network = u32::from(local) & mask_bits;
    if remote_bits & mask_bits != network {
        return None;
    }
    // /31 point-to-point and /32 host routes legitimately use these endpoints.
    if prefix < 31 && (remote_bits == network || remote_bits == network | !mask_bits) {
        return None;
    }
    Some(SubnetEvidence {
        local_address: local,
        netmask: mask,
        prefix_len: prefix,
        interface_index: interface.index,
    })
}

fn directed_boundary(remote: Ipv4Addr, interface: &NetworkInterface) -> bool {
    if interface.internal || interface.family != IpFamily::Ipv4 {
        return false;
    }
    let (IpAddr::V4(local), IpAddr::V4(mask)) = (interface.address, interface.netmask) else {
        return false;
    };
    let Some(prefix) = prefix_len(mask) else {
        return false;
    };
    if prefix >= 31 || !ordinary_unicast(local) {
        return false;
    }
    let network = u32::from(local) & u32::from(mask);
    let remote = u32::from(remote);
    remote == network || remote == network | !u32::from(mask)
}

/// Rank only addresses received through the authenticated peer handshake.
/// Actual subnet matches are eligible independently of observed public address
/// equality. Otherwise the existing same-public hint permits bounded fallback
/// consideration, with unknown locality. Never resolve hostnames or IPv6 here.
pub(crate) fn rank_candidates(
    advertised: &[Ipv4Peer],
    interfaces: &[NetworkInterface],
    local_connection: bool,
    same_public_hint: bool,
) -> Vec<RankedCandidate> {
    if !local_connection {
        return Vec::new();
    }
    let mut ranked: Vec<(usize, RankedCandidate)> = Vec::with_capacity(MAX_CANDIDATES + 1);
    for (order, address) in advertised.iter().enumerate() {
        let Ok(ip) = address.host.parse::<Ipv4Addr>() else {
            continue;
        };
        if address.port == 0 || !ordinary_unicast(ip) {
            continue;
        }
        let subnet = interfaces
            .iter()
            .filter_map(|interface| subnet_evidence(ip, interface))
            .max_by_key(|evidence| evidence.prefix_len);
        if subnet.is_none()
            && interfaces
                .iter()
                .any(|interface| directed_boundary(ip, interface))
        {
            continue;
        }
        if subnet.is_none() && !same_public_hint {
            continue;
        }
        let canonical = Ipv4Peer {
            host: ip.to_string(),
            port: address.port,
        };
        if ranked
            .iter()
            .any(|(_, existing)| existing.address == canonical)
        {
            continue;
        }
        ranked.push((
            order,
            RankedCandidate {
                address: canonical,
                subnet,
            },
        ));
        ranked.sort_by(|(left_order, left), (right_order, right)| {
            right
                .subnet
                .map(|value| value.prefix_len)
                .cmp(&left.subnet.map(|value| value.prefix_len))
                .then(left_order.cmp(right_order))
        });
        ranked.truncate(MAX_CANDIDATES);
    }
    ranked.into_iter().map(|(_, candidate)| candidate).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn address(host: &str) -> Ipv4Peer {
        Ipv4Peer {
            host: host.into(),
            port: 49737,
        }
    }
    fn interface(host: &str, mask: &str) -> NetworkInterface {
        NetworkInterface {
            name: "owned-test-interface".into(),
            address: host.parse().unwrap(),
            netmask: mask.parse().unwrap(),
            family: IpFamily::Ipv4,
            internal: false,
            index: Some(7),
        }
    }
    #[test]
    fn actual_non_octet_mask_wins_without_same_public_hint() {
        let result = rank_candidates(
            &[address("10.1.2.3"), address("10.1.200.4")],
            &[interface("10.1.128.1", "255.255.128.0")],
            true,
            false,
        );
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].address.host, "10.1.200.4");
        let evidence = result[0].subnet.unwrap();
        assert_eq!(evidence.prefix_len, 17);
        assert_eq!(evidence.netmask, Ipv4Addr::new(255, 255, 128, 0));
        assert_eq!(evidence.interface_index, Some(7));
    }

    #[test]
    fn invalid_mask_and_private_address_never_invent_subnet_evidence() {
        let addresses = [address("192.168.8.2")];
        let invalid = [interface("192.168.8.1", "255.0.255.0")];
        assert!(rank_candidates(&addresses, &invalid, true, false).is_empty());
        let hinted = rank_candidates(&addresses, &invalid, true, true);
        assert_eq!(hinted.len(), 1);
        assert_eq!(hinted[0].subnet, None);
        assert!(rank_candidates(&addresses, &[], true, false).is_empty());
        assert!(rank_candidates(&addresses, &invalid, false, true).is_empty());
    }

    #[test]
    fn mask_boundaries_are_not_probed_but_point_to_point_addresses_are_valid() {
        let addresses = [
            address("10.0.0.0"),
            address("10.0.0.255"),
            address("10.0.0.2"),
        ];
        let result = rank_candidates(
            &addresses,
            &[interface("10.0.0.1", "255.255.255.0")],
            true,
            true,
        );
        assert_eq!(
            result
                .iter()
                .map(|item| item.address.host.as_str())
                .collect::<Vec<_>>(),
            ["10.0.0.2"]
        );
        let point_to_point = rank_candidates(
            &[address("10.0.0.2"), address("10.0.0.3")],
            &[interface("10.0.0.2", "255.255.255.254")],
            true,
            false,
        );
        assert_eq!(point_to_point.len(), 2);
        assert!(
            point_to_point
                .iter()
                .all(|item| item.subnet.unwrap().prefix_len == 31)
        );
    }

    #[test]
    fn ranking_is_bounded_deduplicated_and_uses_most_specific_actual_mask() {
        let mut addresses: Vec<_> = (2..30)
            .map(|last| address(&format!("10.0.1.{last}")))
            .collect();
        addresses.push(address("10.0.0.2"));
        addresses.push(address("10.0.0.2"));
        let result = rank_candidates(
            &addresses,
            &[
                interface("10.1.1.1", "255.0.0.0"),
                interface("10.0.0.1", "255.255.255.0"),
            ],
            true,
            false,
        );
        assert_eq!(result.len(), MAX_CANDIDATES);
        assert_eq!(result[0].address.host, "10.0.0.2");
        assert_eq!(result[0].subnet.unwrap().prefix_len, 24);
        assert_eq!(
            result
                .iter()
                .filter(|item| item.address.host == "10.0.0.2")
                .count(),
            1
        );
    }

    #[test]
    fn unsupported_ipv6_hostnames_and_reserved_endpoints_do_not_enter_ipv4_probe_set() {
        let mut addresses = vec![
            address("fe80::1%7"),
            address("example.local"),
            address("127.0.0.1"),
            address("0.0.0.0"),
            address("224.0.0.1"),
            address("255.255.255.255"),
        ];
        addresses.push(Ipv4Peer {
            host: "10.0.0.2".into(),
            port: 0,
        });
        let interfaces = [NetworkInterface {
            name: "owned-v6".into(),
            address: "fe80::2".parse().unwrap(),
            netmask: "ffff:ffff:ffff:ffff::".parse().unwrap(),
            family: IpFamily::Ipv6,
            internal: false,
            index: Some(7),
        }];
        assert!(rank_candidates(&addresses, &interfaces, true, true).is_empty());
    }
}
