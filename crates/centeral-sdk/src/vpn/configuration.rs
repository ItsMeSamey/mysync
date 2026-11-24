//! Canonical configuration binding shared by the Provider and installed VPN helper.
#![forbid(unsafe_code)]
use super::{ExitDestinationPolicy, ExitNetwork, VpnError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::IpAddr;
#[cfg(test)]
use std::net::Ipv4Addr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientDnsPolicy {
    ExitOnly,
    PreserveSplitDomains,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientConfiguration {
    pub network: ExitNetwork,
    pub access: ExitDestinationPolicy,
    pub expires_at_unix_seconds: u64,
    pub dns_policy: ClientDnsPolicy,
}

impl ClientConfiguration {
    pub fn digest(&self) -> Result<String, VpnError> {
        configuration_digest(self)
    }
    /// Structural validation only. The owning actor separately checks current
    /// time, its grant expiry and installed maximum duration before each stage.
    pub fn validate(&self) -> Result<(), VpnError> {
        self.network.validate()?;
        if self.expires_at_unix_seconds == 0 {
            return Err(VpnError::Configuration(
                "An explicit configuration expiry is required",
            ));
        }
        self.network.validate_destination_policy(self.access)?;
        Ok(())
    }
}

/// Binds semantic negotiated settings without depending on JSON map order.
/// Session/peer/Provider/operation identity must be bound separately by the
/// authenticated underlay lease; this digest is not an authorization token.
pub fn configuration_digest(configuration: &ClientConfiguration) -> Result<String, VpnError> {
    let digest = Sha256::digest(configuration_material(configuration)?);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(64);
    for byte in digest {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 15)]));
    }
    Ok(output)
}

fn configuration_material(configuration: &ClientConfiguration) -> Result<Vec<u8>, VpnError> {
    configuration.validate()?;
    let network = &configuration.network;
    let access = configuration.access;
    let dns_count = u16::try_from(network.dns.len())
        .map_err(|_| VpnError::Configuration("Too many DNS addresses"))?;
    let mut bytes = b"centeral.vpn.client-config.v2\0".to_vec();
    bytes.extend_from_slice(&configuration.expires_at_unix_seconds.to_be_bytes());
    bytes.push(match configuration.dns_policy {
        ClientDnsPolicy::ExitOnly => 0,
        ClientDnsPolicy::PreserveSplitDomains => 1,
    });
    bytes.push(match access {
        ExitDestinationPolicy::InternetOnly => 0,
        ExitDestinationPolicy::InternetAndPrivateNetworks => 1,
    });
    bytes.extend_from_slice(&network.mtu.to_be_bytes());
    bytes.extend_from_slice(&network.ipv4.octets());
    match network.ipv6 {
        None => bytes.push(0),
        Some(address) => {
            bytes.push(1);
            bytes.extend_from_slice(&address.octets());
        }
    }
    // DNS ordering can express configured preference and is deliberately retained.
    bytes.extend_from_slice(&dns_count.to_be_bytes());
    for address in &network.dns {
        match address {
            IpAddr::V4(address) => {
                bytes.push(4);
                bytes.extend_from_slice(&address.octets());
            }
            IpAddr::V6(address) => {
                bytes.push(6);
                bytes.extend_from_slice(&address.octets());
            }
        }
    }
    match &network.dns_service {
        None => bytes.push(0),
        Some(service) => {
            bytes.push(if service.is_system_proxy() { 2 } else { 1 });
            bytes.extend_from_slice(&(service.resolver_addresses.len() as u16).to_be_bytes());
            for address in &service.resolver_addresses {
                match address {
                    IpAddr::V4(address) => {
                        bytes.push(4);
                        bytes.extend_from_slice(&address.octets());
                    }
                    IpAddr::V6(address) => {
                        bytes.push(6);
                        bytes.extend_from_slice(&address.octets());
                    }
                }
            }
        }
    }
    Ok(bytes)
}

#[cfg(test)]
mod configuration_binding_tests {
    use super::*;

    fn network() -> ExitNetwork {
        ExitNetwork {
            mtu: 1280,
            ipv4: Ipv4Addr::new(10, 44, 0, 2),
            ipv6: None,
            dns: vec![
                Ipv4Addr::new(1, 1, 1, 1).into(),
                Ipv4Addr::new(9, 9, 9, 9).into(),
            ],
            dns_service: None,
        }
    }

    fn configuration() -> ClientConfiguration {
        ClientConfiguration {
            network: network(),
            access: ExitDestinationPolicy::InternetOnly,
            expires_at_unix_seconds: 1,
            dns_policy: ClientDnsPolicy::ExitOnly,
        }
    }

    #[test]
    fn configuration_wire_layout_is_versioned_and_unambiguous() {
        let mut expected = b"centeral.vpn.client-config.v2\0".to_vec();
        expected.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1, 0]);
        expected.extend_from_slice(&[0, 5, 0, 10, 44, 0, 2, 0, 0, 2, 4, 1, 1, 1, 1, 4, 9, 9, 9, 9]);
        expected.push(0); // absent explicit DNS service capability
        assert_eq!(configuration_material(&configuration()).unwrap(), expected);
    }

    #[test]
    fn configuration_binding_preserves_access_mtu_and_resolver_order() {
        let original = configuration().digest().unwrap();
        let mut changed = configuration();
        changed.access = ExitDestinationPolicy::InternetAndPrivateNetworks;
        assert_ne!(original, changed.digest().unwrap());
        let mut changed = configuration();
        changed.network.mtu += 1;
        assert_ne!(original, changed.digest().unwrap());
        let mut changed = configuration();
        changed.network.dns.reverse();
        assert_ne!(original, changed.digest().unwrap());
        let mut changed = configuration();
        changed.expires_at_unix_seconds += 1;
        assert_ne!(original, changed.digest().unwrap());
        let mut changed = configuration();
        changed.dns_policy = ClientDnsPolicy::PreserveSplitDomains;
        assert_ne!(original, changed.digest().unwrap());
        let mut dual = configuration();
        dual.network.ipv6 = Some("fd90::2".parse().unwrap());
        let dual_digest = dual.digest().unwrap();
        assert_ne!(original, dual_digest);
        dual.network.ipv6 = Some("fd90::3".parse().unwrap());
        assert_ne!(dual_digest, dual.digest().unwrap());
        dual.network.ipv6 = Some("fd90::2".parse().unwrap());
        dual.network
            .dns
            .push("2606:4700:4700::1111".parse().unwrap());
        let dns_digest = dual.digest().unwrap();
        assert_ne!(dual_digest, dns_digest);
        dual.network.dns.reverse();
        assert_ne!(dns_digest, dual.digest().unwrap());
        dual.network.ipv6 = None;
        assert!(dual.digest().is_err());
    }

    #[test]
    fn configuration_binding_rejects_out_of_policy_dns() {
        let mut configuration = configuration();
        configuration.network.dns = vec![Ipv4Addr::new(192, 168, 1, 1).into()];
        assert!(configuration.digest().is_err());
        configuration.access = ExitDestinationPolicy::InternetAndPrivateNetworks;
        assert!(configuration.digest().is_ok());
        configuration.expires_at_unix_seconds = 0;
        assert!(configuration.digest().is_err());
    }
    #[test]
    fn system_dns_changes_digest_and_preserves_legacy_address_json() {
        use super::super::DnsServiceCapability;
        let legacy = r#"{"resolver_addresses":["10.53.0.1"]}"#;
        let direct: DnsServiceCapability = serde_json::from_str(legacy).unwrap();
        assert!(!direct.is_system_proxy());
        assert_eq!(serde_json::to_string(&direct).unwrap(), legacy);
        let mut value = configuration();
        value.network.dns = direct.resolver_addresses.clone();
        value.network.dns_service = Some(direct);
        let direct_digest = value.digest().unwrap();
        value.network.dns_service = Some(DnsServiceCapability::android_system_proxy(
            Ipv4Addr::new(10, 53, 0, 1),
        ));
        assert_ne!(value.digest().unwrap(), direct_digest);
        assert!(
            value
                .network
                .validate_destination_policy(ExitDestinationPolicy::InternetAndPrivateNetworks)
                .is_err()
        );
    }

    #[test]
    fn explicit_dns_capability_changes_digest_and_never_widens_general_access() {
        let mut value = configuration();
        let original = value.digest().unwrap();
        value.network.dns_service = Some(super::super::DnsServiceCapability {
            mode: Default::default(),
            resolver_addresses: value.network.dns.clone(),
        });
        assert_ne!(original, value.digest().unwrap());
        value.network.dns = vec!["192.168.1.1".parse().unwrap()];
        assert!(value.digest().is_err());
        value.network.dns_service = Some(super::super::DnsServiceCapability {
            mode: Default::default(),
            resolver_addresses: value.network.dns.clone(),
        });
        assert!(value.digest().is_ok());
        assert_eq!(value.access, ExitDestinationPolicy::InternetOnly);
    }
}
