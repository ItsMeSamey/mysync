//! IPv4 userspace exit packet boundary. The caller owns the established Provider
//! lane, current Android Network and exact flow socket. This type opens no sockets.
use centeral_sdk::vpn::{ExitDestinationPolicy, ExitNetwork, PacketDirection};
use centeral_sdk::vpn_packet_lane::IncomingVpnPacketBinding;
use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, SocketAddrV4},
};

const HEADER: usize = 20;
const UDP_HEADER: usize = 8;
const MTU: u16 = 1280;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Transport {
    Tcp,
    Udp,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct ExitFlowKey {
    pub(super) client: SocketAddrV4,
    pub(super) destination: SocketAddrV4,
    pub(super) transport: Transport,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PacketError {
    Scope,
    Header,
    Transport,
    OriginalFlow,
}

pub(super) struct ExitPacket<'a> {
    pub(super) key: ExitFlowKey,
    pub(super) transport_bytes: &'a [u8],
}

pub(super) struct Ipv4ExitPolicy {
    network: ExitNetwork,
    expiry: u64,
    system_dns: Option<Ipv4Addr>,
    protected: BTreeSet<Ipv4Addr>,
}

impl Ipv4ExitPolicy {
    pub(super) fn new(
        binding: &IncomingVpnPacketBinding,
        protected: BTreeSet<Ipv4Addr>,
    ) -> Result<Self, PacketError> {
        binding.validate().map_err(|_| PacketError::Scope)?;
        let approval = &binding.admission.approval;
        if binding.access != ExitDestinationPolicy::InternetOnly
            || approval.grant.destination_policy != ExitDestinationPolicy::InternetOnly
            || approval.network.ipv6.is_some()
            || approval.network.mtu != MTU
            || approval.network.dns.is_empty()
            || approval.network.dns.iter().any(|dns| match dns {
                std::net::IpAddr::V4(ip) => protected.contains(ip),
                std::net::IpAddr::V6(_) => true,
            })
            || approval
                .network
                .dns_service
                .as_ref()
                .is_some_and(|dns| dns.resolver_addresses != approval.network.dns)
        {
            return Err(PacketError::Scope);
        }
        let system_dns = if approval
            .network
            .dns_service
            .as_ref()
            .is_some_and(|dns| dns.is_system_proxy())
        {
            match approval.network.dns.as_slice() {
                [std::net::IpAddr::V4(endpoint)] if *endpoint != approval.network.ipv4 => {
                    Some(*endpoint)
                }
                _ => return Err(PacketError::Scope),
            }
        } else {
            None
        };
        Ok(Self {
            system_dns,
            network: approval.network.clone(),
            expiry: approval.grant.expires_at_unix_seconds,
            protected,
        })
    }

    pub(super) fn system_dns_endpoint(&self) -> Option<Ipv4Addr> {
        self.system_dns
    }

    fn is_system_dns(&self, key: ExitFlowKey) -> bool {
        self.system_dns == Some(*key.destination.ip()) && key.destination.port() == 53
    }

    pub(super) fn system_dns_ingress(&self, packet: &[u8], unix: u64) -> bool {
        self.ingress(packet, unix)
            .is_ok_and(|packet| self.is_system_dns(packet.key))
    }

    pub(super) fn check_system_dns_live(&self, unix: u64) -> std::io::Result<()> {
        if self.system_dns.is_none() || unix >= self.expiry {
            return Err(std::io::Error::other(
                "system DNS grant expired or unavailable",
            ));
        }
        Ok(())
    }

    pub(super) fn check_system_dns_reply(&self, bytes: &[u8], unix: u64) -> std::io::Result<()> {
        if !self
            .packet(bytes, unix, PacketDirection::ToClient)
            .is_ok_and(|packet| self.is_system_dns(packet.key))
        {
            return Err(std::io::Error::other("invalid system DNS output packet"));
        }
        Ok(())
    }

    pub(super) fn ingress<'a>(
        &self,
        bytes: &'a [u8],
        now: u64,
    ) -> Result<ExitPacket<'a>, PacketError> {
        self.packet(bytes, now, PacketDirection::FromClient)
    }

    pub(super) fn reply_for(
        &self,
        bytes: &[u8],
        original: ExitFlowKey,
        now: u64,
    ) -> Result<(), PacketError> {
        let packet = self.packet(bytes, now, PacketDirection::ToClient)?;
        if packet.key != original {
            return Err(PacketError::OriginalFlow);
        }
        Ok(())
    }

    pub(super) fn udp_reply(
        &self,
        original: ExitFlowKey,
        payload: &[u8],
        now: u64,
    ) -> Result<Vec<u8>, PacketError> {
        if original.transport != Transport::Udp {
            return Err(PacketError::OriginalFlow);
        }
        if payload.len() > usize::from(self.network.mtu) - HEADER - UDP_HEADER {
            return Err(PacketError::Header);
        }
        let packet = udp(original.destination, original.client, payload);
        self.reply_for(&packet, original, now)?;
        Ok(packet)
    }

    fn packet<'a>(
        &self,
        bytes: &'a [u8],
        now: u64,
        direction: PacketDirection,
    ) -> Result<ExitPacket<'a>, PacketError> {
        if now >= self.expiry {
            return Err(PacketError::Scope);
        }
        let header = bytes.get(..HEADER).ok_or(PacketError::Header)?;
        if header[0] != 0x45
            || header[8] <= u8::from(direction == PacketDirection::FromClient)
            || word(header, 2) as usize != bytes.len()
            || word(header, 6) & !0x4000 != 0
            || checksum(header, 0) != 0
        {
            return Err(PacketError::Header);
        }
        self.network
            .validate_packet_policy(bytes, direction, ExitDestinationPolicy::InternetOnly)
            .map_err(|_| PacketError::Scope)?;
        let source = Ipv4Addr::new(header[12], header[13], header[14], header[15]);
        let destination = Ipv4Addr::new(header[16], header[17], header[18], header[19]);
        let (client_ip, remote) = match direction {
            PacketDirection::FromClient => (source, destination),
            PacketDirection::ToClient => (destination, source),
        };
        let public = ExitDestinationPolicy::InternetOnly.allows(remote.into());
        let resolver =
            self.network.dns_service.as_ref().is_some_and(|capability| {
                capability.permits_packet(bytes, direction).unwrap_or(false)
            });
        if client_ip != self.network.ipv4
            || self.protected.contains(&remote)
            || (!public && !resolver)
        {
            return Err(PacketError::Scope);
        }
        let segment = &bytes[HEADER..];
        let pseudo = transport_sum(source, destination, header[9], segment.len());
        let transport = match header[9] {
            6 if segment.len() >= 20
                && (20..=segment.len()).contains(&(usize::from(segment[12] >> 4) * 4))
                && checksum(segment, pseudo) == 0 =>
            {
                Transport::Tcp
            }
            17 if segment.len() >= UDP_HEADER
                && usize::from(word(segment, 4)) == segment.len()
                && (word(segment, 6) == 0 || checksum(segment, pseudo) == 0) =>
            {
                Transport::Udp
            }
            _ => return Err(PacketError::Transport),
        };
        let (src_port, dst_port) = (word(segment, 0), word(segment, 2));
        if src_port == 0 || dst_port == 0 {
            return Err(PacketError::Transport);
        }
        let (client_port, remote_port) = match direction {
            PacketDirection::FromClient => (src_port, dst_port),
            PacketDirection::ToClient => (dst_port, src_port),
        };
        if let Some(endpoint) = self.system_dns
            && (remote_port == 53 || remote == endpoint)
            && (remote_port != 53 || remote != endpoint)
        {
            return Err(PacketError::Scope);
        }
        let key = ExitFlowKey {
            client: SocketAddrV4::new(client_ip, client_port),
            destination: SocketAddrV4::new(remote, remote_port),
            transport,
        };
        Ok(ExitPacket {
            key,
            transport_bytes: segment,
        })
    }
}

fn word(bytes: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([bytes[offset], bytes[offset + 1]])
}

pub(super) fn checksum(bytes: &[u8], mut sum: u32) -> u16 {
    for pair in bytes.chunks(2) {
        sum += u32::from(u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)]));
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

pub(super) fn transport_sum(src: Ipv4Addr, dst: Ipv4Addr, protocol: u8, len: usize) -> u32 {
    let (src, dst) = (src.octets(), dst.octets());
    [
        word(&src, 0),
        word(&src, 2),
        word(&dst, 0),
        word(&dst, 2),
        u16::from(protocol),
    ]
    .into_iter()
    .map(u32::from)
    .sum::<u32>()
        + len as u32
}

fn udp(src: SocketAddrV4, dst: SocketAddrV4, payload: &[u8]) -> Vec<u8> {
    let len = UDP_HEADER + payload.len();
    let mut bytes = vec![0; HEADER + len];
    bytes[0] = 0x45;
    bytes[2..4].copy_from_slice(&((HEADER + len) as u16).to_be_bytes());
    bytes[6] = 0x40;
    bytes[8] = 64;
    bytes[9] = 17;
    bytes[12..16].copy_from_slice(&src.ip().octets());
    bytes[16..20].copy_from_slice(&dst.ip().octets());
    let sum = checksum(&bytes[..HEADER], 0);
    bytes[10..12].copy_from_slice(&sum.to_be_bytes());
    bytes[20..22].copy_from_slice(&src.port().to_be_bytes());
    bytes[22..24].copy_from_slice(&dst.port().to_be_bytes());
    bytes[24..26].copy_from_slice(&(len as u16).to_be_bytes());
    bytes[28..].copy_from_slice(payload);
    let sum = checksum(
        &bytes[HEADER..],
        transport_sum(*src.ip(), *dst.ip(), 17, len),
    );
    bytes[26..28].copy_from_slice(&(if sum == 0 { 0xffff } else { sum }).to_be_bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::SessionPeerRecord;
    use centeral_sdk::vpn::{DnsServiceCapability, ExitNodeGrant};
    use centeral_sdk::vpn_packet_lane::{
        IncomingVpnPacketAdmission, IncomingVpnPacketApproval, VERSION,
    };

    // Match the typed incoming lane used by android_exit_flows: the grant belongs
    // to the remote peer, while the approval records the local Provider account.
    fn binding(network: ExitNetwork) -> IncomingVpnPacketBinding {
        let peer = SessionPeerRecord {
            session_id: "owned".into(),
            account_public_key: "22".repeat(32),
            device_id: "33".repeat(32),
            initiated_by_local: false,
        };
        IncomingVpnPacketBinding {
            version: VERSION,
            admission: IncomingVpnPacketAdmission {
                admission_id: "44".repeat(16),
                approval: IncomingVpnPacketApproval {
                    account_public_key: "11".repeat(32),
                    session_id: peer.session_id.clone(),
                    peer: peer.clone(),
                    grant: ExitNodeGrant {
                        grant_id: "owned".into(),
                        account_public_key: peer.account_public_key,
                        device_id: peer.device_id,
                        expires_at_unix_seconds: 100,
                        destination_policy: ExitDestinationPolicy::InternetOnly,
                        dns_service: network.dns_service.clone(),
                    },
                    network,
                },
            },
            handshake_nonce: "55".repeat(16),
            access: ExitDestinationPolicy::InternetOnly,
            after_sequence: 1,
        }
    }

    fn system_dns_binding() -> (IncomingVpnPacketBinding, SocketAddrV4, SocketAddrV4) {
        let client = "100.90.0.2:43210".parse::<SocketAddrV4>().unwrap();
        let resolver = "100.90.0.1:53".parse::<SocketAddrV4>().unwrap();
        let network = ExitNetwork {
            mtu: MTU,
            ipv4: *client.ip(),
            ipv6: None,
            dns: vec![(*resolver.ip()).into()],
            dns_service: Some(DnsServiceCapability::android_system_proxy(*resolver.ip())),
        };
        (binding(network), client, resolver)
    }

    const DNS_QUERY: &[u8] =
        b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x07example\x03com\x00\x00\x01\x00\x01";

    fn scope() -> (Ipv4ExitPolicy, SocketAddrV4, SocketAddrV4) {
        let client = "100.90.0.2:43210".parse::<SocketAddrV4>().unwrap();
        let public = "1.1.1.1:53".parse().unwrap();
        let network = ExitNetwork {
            mtu: MTU,
            ipv4: *client.ip(),
            ipv6: None,
            dns: vec![Ipv4Addr::new(1, 1, 1, 1).into()],
            dns_service: None,
        };
        (
            Ipv4ExitPolicy::new(&binding(network), BTreeSet::new()).unwrap(),
            client,
            public,
        )
    }

    #[test]
    fn bound_udp_round_trip_and_only_exact_return_tuple() {
        let (policy, client, public) = scope();
        let bytes = udp(client, public, b"query");
        let ingress = policy.ingress(&bytes, 99).unwrap();
        assert_eq!(&ingress.transport_bytes[UDP_HEADER..], b"query");
        let returned = policy.udp_reply(ingress.key, b"reply", 99).unwrap();
        assert!(policy.reply_for(&returned, ingress.key, 99).is_ok());
        let changed = ExitFlowKey {
            destination: "1.1.1.1:54".parse().unwrap(),
            ..ingress.key
        };
        assert_eq!(
            policy.reply_for(&returned, changed, 99),
            Err(PacketError::OriginalFlow)
        );
    }

    #[test]
    fn no_private_dns_wrong_client_expired_or_corrupt_payload() {
        let (policy, client, public) = scope();
        let private = "192.168.1.1:53".parse().unwrap();
        let wrong = "100.90.0.3:43210".parse().unwrap();
        assert!(matches!(
            policy.ingress(&udp(client, private, b"x"), 99),
            Err(PacketError::Scope)
        ));
        assert!(matches!(
            policy.ingress(&udp(wrong, public, b"x"), 99),
            Err(PacketError::Scope)
        ));
        let mut packet = udp(client, public, b"x");
        assert!(matches!(
            policy.ingress(&packet, 100),
            Err(PacketError::Scope)
        ));
        packet[28] ^= 1;
        assert!(matches!(
            policy.ingress(&packet, 99),
            Err(PacketError::Transport)
        ));
    }

    #[test]
    fn negotiated_private_resolver_is_only_port_53_and_exact_reverse_tuple() {
        let (mut policy, client, _) = scope();
        let resolver: SocketAddrV4 = "192.168.1.1:53".parse().unwrap();
        policy.network.dns = vec![(*resolver.ip()).into()];
        policy.network.dns_service = Some(centeral_sdk::vpn::DnsServiceCapability {
            mode: Default::default(),
            resolver_addresses: policy.network.dns.clone(),
        });
        let ingress = udp(client, resolver, b"query");
        let key = policy.ingress(&ingress, 99).unwrap().key;
        assert!(policy.udp_reply(key, b"answer", 99).is_ok());
        for remote in ["192.168.1.1:80", "192.168.1.2:53"] {
            assert!(matches!(
                policy.ingress(&udp(client, remote.parse().unwrap(), b"x"), 99),
                Err(PacketError::Scope)
            ));
            assert_eq!(
                policy.reply_for(&udp(remote.parse().unwrap(), client, b"x"), key, 99),
                Err(PacketError::Scope)
            );
        }
    }

    #[test]
    fn checks_tcp_checksum_before_any_connection_attempt() {
        let (policy, client, public) = scope();
        let remote = SocketAddrV4::new(*public.ip(), 443);
        let mut frame = udp(client, remote, &[0; 12]);
        frame[9] = 6;
        frame[10..12].fill(0);
        let header_sum = checksum(&frame[..HEADER], 0);
        frame[10..12].copy_from_slice(&header_sum.to_be_bytes());
        frame[24..].fill(0);
        frame[32] = 0x50;
        frame[33] = 0x02;
        let sum = checksum(
            &frame[HEADER..],
            transport_sum(*client.ip(), *remote.ip(), 6, 20),
        );
        frame[36..38].copy_from_slice(&sum.to_be_bytes());
        let packet = policy.ingress(&frame, 99).unwrap();
        assert_eq!(packet.key.transport, Transport::Tcp);
        assert!(centeral_sdk::device_dns::subnet_tcp::valid_initial_syn(
            *client.ip(),
            *remote.ip(),
            packet.transport_bytes,
        ));
        frame[33] = 0x12;
        assert!(matches!(
            policy.ingress(&frame, 99),
            Err(PacketError::Transport)
        ));
    }

    #[test]
    fn public_transport_host_remains_excluded_even_when_also_configured_as_dns() {
        let (mut policy, client, public) = scope();
        policy.network.dns_service = Some(centeral_sdk::vpn::DnsServiceCapability {
            mode: Default::default(),
            resolver_addresses: policy.network.dns.clone(),
        });
        policy.protected.insert(*public.ip());
        assert!(matches!(
            policy.ingress(&udp(client, public, b"query"), 99),
            Err(PacketError::Scope)
        ));
    }

    #[test]
    fn no_fragment_low_hop_v6_or_out_of_scope_return() {
        let (policy, client, public) = scope();
        let bytes = udp(client, public, b"x");
        let key = policy.ingress(&bytes, 99).unwrap().key;
        for (offset, changed) in [(0, 0x60), (6, 0x20), (8, 1)] {
            let mut malformed = bytes.clone();
            malformed[offset] = changed;
            malformed[10..12].fill(0);
            let sum = checksum(&malformed[..HEADER], 0);
            malformed[10..12].copy_from_slice(&sum.to_be_bytes());
            assert!(matches!(
                policy.ingress(&malformed, 99),
                Err(PacketError::Header)
            ));
        }
        let private = "192.168.1.1:53".parse().unwrap();
        assert_eq!(
            policy.reply_for(&udp(private, client, b"x"), key, 99),
            Err(PacketError::Scope)
        );
    }
    #[test]
    fn constructor_admits_only_approved_system_dns_and_preserves_return_flow_scope() {
        let (binding, client, resolver) = system_dns_binding();
        binding.validate().unwrap();
        let policy = Ipv4ExitPolicy::new(&binding, BTreeSet::new()).unwrap();
        assert_eq!(policy.system_dns_endpoint(), Some(*resolver.ip()));
        assert!(policy.check_system_dns_live(99).is_ok());
        let query = udp(client, resolver, DNS_QUERY);
        let request = policy.ingress(&query, 99).unwrap();
        assert_eq!(request.key.client, client);
        assert_eq!(request.key.destination, resolver);
        assert_eq!(request.key.transport, Transport::Udp);
        assert_eq!(&request.transport_bytes[UDP_HEADER..], DNS_QUERY);
        assert!(policy.system_dns_ingress(&query, 99));
        assert!(policy.check_system_dns_reply(&query, 99).is_err());

        let mut answer = DNS_QUERY.to_vec();
        answer[2..4].copy_from_slice(&[0x81, 0x83]); // QR, NXDOMAIN; retain the question.
        let reply = policy.udp_reply(request.key, &answer, 99).unwrap();
        assert!(policy.check_system_dns_reply(&reply, 99).is_ok());
        assert_eq!(policy.reply_for(&reply, request.key, 99), Ok(()));
        assert!(!policy.system_dns_ingress(&reply, 99));

        // Packet scope is not conntrack: a second nonzero client port is valid
        // DNS traffic, but cannot satisfy the first request's exact return tuple.
        let other_client = SocketAddrV4::new(*client.ip(), client.port() + 1);
        let other_reply = udp(resolver, other_client, &answer);
        assert!(policy.check_system_dns_reply(&other_reply, 99).is_ok());
        assert_eq!(
            policy.reply_for(&other_reply, request.key, 99),
            Err(PacketError::OriginalFlow)
        );
    }

    #[test]
    fn constructed_system_dns_rejects_other_clients_ports_and_remote_endpoints() {
        let (binding, client, resolver) = system_dns_binding();
        let policy = Ipv4ExitPolicy::new(&binding, BTreeSet::new()).unwrap();
        for (source, destination) in [
            ("100.90.0.3:43210".parse().unwrap(), resolver),
            (SocketAddrV4::new(*client.ip(), 0), resolver),
            (client, SocketAddrV4::new(*resolver.ip(), 0)),
            (client, SocketAddrV4::new(*resolver.ip(), 54)),
            (client, "100.90.0.3:53".parse().unwrap()),
            (client, "8.8.8.8:53".parse().unwrap()),
            (client, "192.168.1.1:443".parse().unwrap()),
        ] {
            assert!(
                policy
                    .ingress(&udp(source, destination, DNS_QUERY), 99)
                    .is_err()
            );
            assert!(!policy.system_dns_ingress(&udp(source, destination, DNS_QUERY), 99));
            assert!(
                policy
                    .check_system_dns_reply(&udp(destination, source, DNS_QUERY), 99)
                    .is_err()
            );
        }

        // An ordinary public Internet flow remains usable, but is never DNS-proxy output.
        let public = "8.8.8.8:443".parse().unwrap();
        let query = udp(client, public, DNS_QUERY);
        let request = policy.ingress(&query, 99).unwrap();
        assert!(!policy.system_dns_ingress(&query, 99));
        let reply = policy.udp_reply(request.key, DNS_QUERY, 99).unwrap();
        assert_eq!(policy.reply_for(&reply, request.key, 99), Ok(()));
        assert!(policy.check_system_dns_reply(&reply, 99).is_err());
    }

    #[test]
    fn constructed_system_dns_expiry_blocks_ingress_liveness_and_reply_at_boundary() {
        let (binding, client, resolver) = system_dns_binding();
        let policy = Ipv4ExitPolicy::new(&binding, BTreeSet::new()).unwrap();
        let query = udp(client, resolver, DNS_QUERY);
        let key = policy.ingress(&query, 99).unwrap().key;
        let reply = policy.udp_reply(key, DNS_QUERY, 99).unwrap();
        for now in [100, 101, u64::MAX] {
            assert!(!policy.system_dns_ingress(&query, now));
            assert!(matches!(
                policy.ingress(&query, now),
                Err(PacketError::Scope)
            ));
            assert!(policy.check_system_dns_live(now).is_err());
            assert!(policy.check_system_dns_reply(&reply, now).is_err());
            assert_eq!(policy.reply_for(&reply, key, now), Err(PacketError::Scope));
            assert_eq!(
                policy.udp_reply(key, DNS_QUERY, now),
                Err(PacketError::Scope)
            );
        }
    }

    #[test]
    fn constructed_system_dns_rejects_malformed_packets_in_both_directions() {
        let (binding, client, resolver) = system_dns_binding();
        let policy = Ipv4ExitPolicy::new(&binding, BTreeSet::new()).unwrap();
        for valid in [
            udp(client, resolver, DNS_QUERY),
            udp(resolver, client, DNS_QUERY),
        ] {
            let mut malformed = vec![
                valid[..HEADER - 1].to_vec(),
                valid[..valid.len() - 1].to_vec(),
            ];
            let mut checksum_error = valid.clone();
            checksum_error[HEADER + UDP_HEADER] ^= 1;
            malformed.push(checksum_error);
            let mut length_error = valid.clone();
            length_error[24..26].copy_from_slice(&8u16.to_be_bytes());
            malformed.push(length_error);
            let mut ip_checksum_error = valid.clone();
            ip_checksum_error[10] ^= 1;
            malformed.push(ip_checksum_error);
            for (offset, value) in [(0, 0x60), (6, 0x20), (8, 0)] {
                let mut packet = valid.clone();
                packet[offset] = value;
                packet[10..12].fill(0);
                let sum = checksum(&packet[..HEADER], 0);
                packet[10..12].copy_from_slice(&sum.to_be_bytes());
                malformed.push(packet);
            }
            for packet in malformed {
                assert!(!policy.system_dns_ingress(&packet, 99));
                assert!(policy.check_system_dns_reply(&packet, 99).is_err());
            }
        }
    }

    #[test]
    fn direct_dns_does_not_gain_system_proxy_authority() {
        let (policy, client, resolver) = scope();
        assert_eq!(policy.system_dns_endpoint(), None);
        assert!(policy.check_system_dns_live(99).is_err());
        let query = udp(client, resolver, DNS_QUERY);
        let key = policy.ingress(&query, 99).unwrap().key;
        assert!(!policy.system_dns_ingress(&query, 99));
        let reply = policy.udp_reply(key, DNS_QUERY, 99).unwrap();
        assert_eq!(policy.reply_for(&reply, key, 99), Ok(()));
        assert!(policy.check_system_dns_reply(&reply, 99).is_err());
    }

    #[test]
    fn constructor_rejects_protected_dns_and_retains_other_protected_hosts() {
        let (direct, _, public) = scope();
        let (system, client, resolver) = system_dns_binding();
        for (binding, endpoint) in [
            (binding(direct.network), *public.ip()),
            (system.clone(), *resolver.ip()),
        ] {
            binding.validate().unwrap();
            assert!(matches!(
                Ipv4ExitPolicy::new(&binding, BTreeSet::from([endpoint])),
                Err(PacketError::Scope)
            ));
        }
        let remote = "8.8.8.8:443".parse::<SocketAddrV4>().unwrap();
        let policy = Ipv4ExitPolicy::new(&system, BTreeSet::from([*remote.ip()])).unwrap();
        assert!(policy.system_dns_ingress(&udp(client, resolver, DNS_QUERY), 99));
        assert!(matches!(
            policy.ingress(&udp(client, remote, DNS_QUERY), 99),
            Err(PacketError::Scope)
        ));
        let original = ExitFlowKey {
            client,
            destination: remote,
            transport: Transport::Udp,
        };
        assert_eq!(
            policy.reply_for(&udp(remote, client, DNS_QUERY), original, 99),
            Err(PacketError::Scope)
        );
    }

    #[test]
    fn constructor_requires_full_incoming_binding_and_original_dns_approval() {
        type BindingChange = (&'static str, fn(&mut IncomingVpnPacketBinding));
        let changes: &[BindingChange] = &[
            ("version", |b| b.version += 1),
            ("nonce", |b| b.handshake_nonce = "invalid".into()),
            ("admission", |b| b.admission.admission_id.clear()),
            ("local account", |b| {
                b.admission.approval.account_public_key.clear()
            }),
            ("session", |b| {
                b.admission.approval.peer.session_id = "other".into()
            }),
            ("incoming peer", |b| {
                b.admission.approval.peer.initiated_by_local = true
            }),
            ("grant account", |b| {
                b.admission.approval.grant.account_public_key = "66".repeat(32)
            }),
            ("grant device", |b| {
                b.admission.approval.grant.device_id = "77".repeat(32)
            }),
            ("expanded access", |b| {
                b.access = ExitDestinationPolicy::InternetAndPrivateNetworks
            }),
            ("missing DNS approval", |b| {
                b.admission.approval.grant.dns_service = None
            }),
            ("empty resolvers", |b| {
                b.admission.approval.network.dns.clear()
            }),
            ("substituted resolver", |b| {
                b.admission.approval.network.dns[0] = Ipv4Addr::new(8, 8, 8, 8).into()
            }),
            ("client as DNS endpoint", |b| {
                let approval = &mut b.admission.approval;
                let endpoint = approval.network.ipv4;
                let service = DnsServiceCapability::android_system_proxy(endpoint);
                approval.network.dns = vec![endpoint.into()];
                approval.network.dns_service = Some(service.clone());
                approval.grant.dns_service = Some(service);
            }),
        ];
        let (original, _, _) = system_dns_binding();
        original.validate().unwrap();
        for (name, change) in changes {
            let mut binding = original.clone();
            change(&mut binding);
            assert!(binding.validate().is_err(), "{name}");
            assert!(
                matches!(
                    Ipv4ExitPolicy::new(&binding, BTreeSet::new()),
                    Err(PacketError::Scope)
                ),
                "{name}"
            );
        }
    }

    #[test]
    fn constructor_rejects_sdk_valid_networks_outside_android_ipv4_profile() {
        let (policy, _, _) = scope();
        let original = binding(policy.network);
        let mut larger_mtu = original.clone();
        larger_mtu.admission.approval.network.mtu = 1400;
        let mut dual_stack = original.clone();
        dual_stack.admission.approval.network.ipv6 = Some("fd00::2".parse().unwrap());
        let mut wider_grant = original.clone();
        wider_grant.admission.approval.grant.destination_policy =
            ExitDestinationPolicy::InternetAndPrivateNetworks;
        let mut wider_access = wider_grant.clone();
        wider_access.access = ExitDestinationPolicy::InternetAndPrivateNetworks;
        for (name, binding) in [
            ("larger MTU", larger_mtu),
            ("IPv6", dual_stack),
            ("wider original grant", wider_grant),
            ("wider selected access", wider_access),
        ] {
            binding.validate().unwrap();
            assert!(
                matches!(
                    Ipv4ExitPolicy::new(&binding, BTreeSet::new()),
                    Err(PacketError::Scope)
                ),
                "{name}"
            );
        }
    }
}
