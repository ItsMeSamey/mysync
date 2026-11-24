//! Bounded setup messages inside an already authenticated VPN datagram session.
//! No TUN/default route may be established until a matching configuration is
//! received from the exact Provider-owned peer and ordinary OS consent exists.

use centeral_sdk::protocol::SessionPeerRecord;
use centeral_sdk::vpn::{ExitDestinationPolicy, ExitNetwork, VpnError};
use serde::{Deserialize, Serialize};

const MAGIC: &[u8; 5] = b"CVPC\x01";
pub const MAX_CONTROL_BYTES: usize = 2048;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Control {
    Hello {
        nonce: String,
        access: ExitDestinationPolicy,
    },
    HelloSystemDns {
        nonce: String,
        access: ExitDestinationPolicy,
    },
    Configured {
        nonce: String,
        network: ExitNetwork,
        access: ExitDestinationPolicy,
    },
    Ready {
        nonce: String,
    },
    Established {
        nonce: String,
    },
    Rejected {
        nonce: String,
        reason: Rejection,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rejection {
    PermissionDenied,
    BackendUnavailable,
    Cancelled,
}

impl Control {
    pub fn encode(&self) -> Result<Vec<u8>, VpnError> {
        self.validate()?;
        let json =
            serde_json::to_vec(self).map_err(|_| VpnError::Packet("invalid VPN setup message"))?;
        if json.len() + MAGIC.len() > MAX_CONTROL_BYTES {
            return Err(VpnError::Packet("VPN setup message exceeds limit"));
        }
        let mut bytes = Vec::with_capacity(MAGIC.len() + json.len());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&json);
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, VpnError> {
        if bytes.len() > MAX_CONTROL_BYTES || !bytes.starts_with(MAGIC) {
            return Err(VpnError::Packet("not a VPN setup message"));
        }
        let message: Self = serde_json::from_slice(&bytes[MAGIC.len()..])
            .map_err(|_| VpnError::Packet("invalid VPN setup message"))?;
        message.validate()?;
        Ok(message)
    }

    pub fn hello_parts(&self) -> Option<(&str, ExitDestinationPolicy, bool)> {
        match self {
            Self::Hello { nonce, access } => Some((nonce, *access, false)),
            Self::HelloSystemDns { nonce, access } => Some((nonce, *access, true)),
            _ => None,
        }
    }

    fn validate(&self) -> Result<(), VpnError> {
        let nonce = match self {
            Self::Hello { nonce, .. }
            | Self::HelloSystemDns { nonce, .. }
            | Self::Ready { nonce }
            | Self::Established { nonce }
            | Self::Rejected { nonce, .. } => nonce,
            Self::Configured {
                nonce,
                network,
                access,
            } => {
                network.validate_destination_policy(*access)?;
                nonce
            }
        };
        if nonce.len() != 32 || !nonce.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(VpnError::Packet("invalid VPN setup nonce"));
        }
        Ok(())
    }
}

/// The exit backend owns one network configuration for the whole handshake.
/// Duplicate messages only repeat its response; they cannot allocate a new TUN
/// or change an already selected address. The caller enforces exact peer binding.
pub struct HostNegotiation {
    network: ExitNetwork,
    allowed: ExitDestinationPolicy,
    nonce: Option<String>,
    selected_access: Option<ExitDestinationPolicy>,
    established: bool,
}

impl HostNegotiation {
    pub fn new(network: ExitNetwork, allowed: ExitDestinationPolicy) -> Result<Self, VpnError> {
        network.validate()?;
        Ok(Self {
            network,
            allowed,
            nonce: None,
            selected_access: None,
            established: false,
        })
    }

    pub fn handle(&mut self, message: Control) -> Result<Control, VpnError> {
        message.validate()?;
        let system_dns = matches!(&message, Control::HelloSystemDns { .. });
        match message {
            Control::Hello { nonce, access } | Control::HelloSystemDns { nonce, access } => {
                if self.network.uses_android_system_dns() != system_dns {
                    return Ok(Control::Rejected {
                        nonce,
                        reason: Rejection::BackendUnavailable,
                    });
                }
                if self
                    .nonce
                    .as_ref()
                    .is_some_and(|selected| selected != &nonce)
                {
                    return Err(VpnError::Session);
                }
                if self
                    .selected_access
                    .is_some_and(|selected| selected != access)
                {
                    return Err(VpnError::Permission);
                }
                if access == ExitDestinationPolicy::InternetAndPrivateNetworks
                    && self.allowed != ExitDestinationPolicy::InternetAndPrivateNetworks
                {
                    return Ok(Control::Rejected {
                        nonce,
                        reason: Rejection::PermissionDenied,
                    });
                }
                if self.network.validate_destination_policy(access).is_err() {
                    return Ok(Control::Rejected {
                        nonce,
                        reason: Rejection::BackendUnavailable,
                    });
                }
                self.nonce = Some(nonce.clone());
                self.selected_access = Some(access);
                Ok(Control::Configured {
                    nonce,
                    network: self.network.clone(),
                    access,
                })
            }
            Control::Ready { nonce }
                if self.nonce.as_ref() == Some(&nonce) && self.selected_access.is_some() =>
            {
                self.established = true;
                Ok(Control::Established { nonce })
            }
            _ => Err(VpnError::Packet("unexpected exit-node setup message")),
        }
    }

    pub fn established(&self) -> bool {
        self.established
    }

    pub fn established_nonce(&self) -> Result<&str, VpnError> {
        if !self.established {
            return Err(VpnError::Session);
        }
        self.nonce.as_deref().ok_or(VpnError::Session)
    }

    pub fn selected_access(&self) -> Result<ExitDestinationPolicy, VpnError> {
        self.selected_access.ok_or(VpnError::Session)
    }
}

/// Holds one original Provider peer binding through negotiation. Repeated Hello
/// messages are safe to resend over a lossy datagram session; their nonce never
/// changes. Retain this owner through the handshake and discard it on disconnect.
pub struct ClientNegotiation {
    peer: SessionPeerRecord,
    nonce: String,
    access: ExitDestinationPolicy,
    selected_network: Option<ExitNetwork>,
    system_dns: bool,
}

impl ClientNegotiation {
    pub fn new(peer: SessionPeerRecord, access: ExitDestinationPolicy) -> Result<Self, VpnError> {
        if peer.session_id.is_empty() || !peer.initiated_by_local {
            return Err(VpnError::Session);
        }
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce)
            .map_err(|_| VpnError::Configuration("random source unavailable"))?;
        Ok(Self {
            peer,
            nonce: nonce.iter().map(|byte| format!("{byte:02x}")).collect(),
            access,
            selected_network: None,
            system_dns: false,
        })
    }

    pub fn new_system_dns(
        peer: SessionPeerRecord,
        access: ExitDestinationPolicy,
    ) -> Result<Self, VpnError> {
        if access != ExitDestinationPolicy::InternetOnly {
            return Err(VpnError::Permission);
        }
        let mut owner = Self::new(peer, access)?;
        owner.system_dns = true;
        Ok(owner)
    }

    pub fn hello(&self) -> Control {
        if self.system_dns {
            return Control::HelloSystemDns {
                nonce: self.nonce.clone(),
                access: self.access,
            };
        }
        Control::Hello {
            nonce: self.nonce.clone(),
            access: self.access,
        }
    }

    pub fn accept_configuration(
        &mut self,
        current_peer: &SessionPeerRecord,
        message: Control,
    ) -> Result<&ExitNetwork, VpnError> {
        if current_peer != &self.peer {
            return Err(VpnError::Session);
        }
        let Control::Configured {
            nonce,
            network,
            access,
        } = message
        else {
            return Err(VpnError::Packet("expected an exit-node configuration"));
        };
        if nonce != self.nonce
            || access != self.access
            || network.uses_android_system_dns() != self.system_dns
        {
            return Err(VpnError::Packet("configuration belongs to another attempt"));
        }
        network.validate_destination_policy(access)?;
        if self
            .selected_network
            .as_ref()
            .is_some_and(|selected| selected != &network)
        {
            return Err(VpnError::Packet(
                "exit-node configuration changed during negotiation",
            ));
        }
        self.selected_network = Some(network);
        Ok(self.selected_network.as_ref().expect("selected network"))
    }

    /// Call only after the TUN/route backend successfully establishes this exact
    /// configuration. This is a wire acknowledgement, not a backend-ready claim.
    pub fn ready(&self) -> Result<Control, VpnError> {
        if self.selected_network.is_none() {
            return Err(VpnError::Packet("exit-node configuration is not selected"));
        }
        Ok(Control::Ready {
            nonce: self.nonce.clone(),
        })
    }

    pub fn confirm_established(
        &self,
        current_peer: &SessionPeerRecord,
        message: &Control,
    ) -> Result<(), VpnError> {
        if current_peer != &self.peer || self.selected_network.is_none() {
            return Err(VpnError::Session);
        }
        match message {
            Control::Established { nonce } if nonce == &self.nonce => Ok(()),
            _ => Err(VpnError::Packet("exit-node readiness was not confirmed")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn peer() -> SessionPeerRecord {
        SessionPeerRecord {
            session_id: "one".into(),
            account_public_key: "ab".repeat(32),
            device_id: "cd".repeat(32),
            initiated_by_local: true,
        }
    }
    fn network() -> ExitNetwork {
        ExitNetwork {
            mtu: 1280,
            ipv4: Ipv4Addr::new(100, 90, 0, 2),
            ipv6: None,
            dns: vec![Ipv4Addr::new(1, 1, 1, 1).into()],
            dns_service: None,
        }
    }
    #[test]
    fn system_dns_requires_original_opt_in_before_ready() {
        let access = ExitDestinationPolicy::InternetOnly;
        let mut direct = ClientNegotiation::new(peer(), access).unwrap();
        let mut proxy = ClientNegotiation::new_system_dns(peer(), access).unwrap();
        let mut offered = network();
        let endpoint = Ipv4Addr::new(10, 53, 0, 1);
        offered.dns = vec![endpoint.into()];
        offered.dns_service =
            Some(centeral_sdk::vpn::DnsServiceCapability::android_system_proxy(endpoint));
        let mut host = HostNegotiation::new(offered, access).unwrap();
        assert!(matches!(
            host.handle(direct.hello()).unwrap(),
            Control::Rejected { .. }
        ));
        assert!(!host.established());
        let reply = host
            .handle(Control::decode(&proxy.hello().encode().unwrap()).unwrap())
            .unwrap();
        let Control::Configured { network, .. } = &reply else {
            panic!("proxy configuration required")
        };
        let Control::Hello { nonce, .. } = direct.hello() else {
            panic!("original direct hello")
        };
        assert!(
            direct
                .accept_configuration(
                    &peer(),
                    Control::Configured {
                        nonce,
                        access,
                        network: network.clone()
                    }
                )
                .is_err()
        );
        assert!(direct.ready().is_err());
        proxy.accept_configuration(&peer(), reply).unwrap();
        let established = host.handle(proxy.ready().unwrap()).unwrap();
        proxy.confirm_established(&peer(), &established).unwrap();
        assert!(host.established());
    }

    #[test]
    fn stale_peer_or_nonce_cannot_select_a_route() {
        let mut state =
            ClientNegotiation::new(peer(), ExitDestinationPolicy::InternetOnly).unwrap();
        assert!(state.ready().is_err());
        let Control::Hello { nonce, .. } = state.hello() else {
            unreachable!()
        };
        let config = Control::Configured {
            nonce,
            network: network(),
            access: ExitDestinationPolicy::InternetOnly,
        };
        let mut other = peer();
        other.session_id = "two".into();
        assert!(state.accept_configuration(&other, config.clone()).is_err());
        assert!(
            state
                .accept_configuration(
                    &peer(),
                    Control::Configured {
                        nonce: "00".repeat(16),
                        network: network(),
                        access: ExitDestinationPolicy::InternetOnly,
                    }
                )
                .is_err()
        );
        state
            .accept_configuration(&peer(), Control::decode(&config.encode().unwrap()).unwrap())
            .unwrap();
        assert!(state.ready().is_ok());
        let Control::Configured {
            nonce,
            mut network,
            access,
        } = config
        else {
            unreachable!()
        };
        network.ipv4 = Ipv4Addr::new(100, 90, 0, 6);
        assert!(
            state
                .accept_configuration(
                    &peer(),
                    Control::Configured {
                        nonce,
                        network,
                        access
                    }
                )
                .is_err()
        );
    }
    #[test]
    fn configuration_requires_dns_and_bounded_control_frame() {
        let mut config = network();
        config.dns.clear();
        assert!(
            Control::Configured {
                nonce: "ab".repeat(16),
                network: config,
                access: ExitDestinationPolicy::InternetOnly,
            }
            .encode()
            .is_err()
        );
        assert!(Control::decode(&vec![0; MAX_CONTROL_BYTES + 1]).is_err());
    }

    #[test]
    fn repeated_handshake_does_not_expand_grants_or_change_its_network() {
        let mut host =
            HostNegotiation::new(network(), ExitDestinationPolicy::InternetOnly).unwrap();
        let mut client =
            ClientNegotiation::new(peer(), ExitDestinationPolicy::InternetOnly).unwrap();
        let hello = client.hello();
        let config = host.handle(hello.clone()).unwrap();
        assert_eq!(host.handle(hello).unwrap(), config);
        client.accept_configuration(&peer(), config).unwrap();
        let ready = client.ready().unwrap();
        let established = host.handle(ready.clone()).unwrap();
        client.confirm_established(&peer(), &established).unwrap();
        assert_eq!(host.handle(ready).unwrap(), established);
        assert!(host.established());
        let rejected = HostNegotiation::new(network(), ExitDestinationPolicy::InternetOnly)
            .unwrap()
            .handle(Control::Hello {
                nonce: "ab".repeat(16),
                access: ExitDestinationPolicy::InternetAndPrivateNetworks,
            })
            .unwrap();
        assert!(matches!(
            rejected,
            Control::Rejected {
                reason: Rejection::PermissionDenied,
                ..
            }
        ));
        let mut broad_host =
            HostNegotiation::new(network(), ExitDestinationPolicy::InternetAndPrivateNetworks)
                .unwrap();
        let response = broad_host
            .handle(Control::Hello {
                nonce: "ef".repeat(16),
                access: ExitDestinationPolicy::InternetOnly,
            })
            .unwrap();
        assert!(matches!(
            response,
            Control::Configured {
                access: ExitDestinationPolicy::InternetOnly,
                ..
            }
        ));
        assert_eq!(
            broad_host.selected_access().unwrap(),
            ExitDestinationPolicy::InternetOnly
        );
        assert!(
            broad_host
                .handle(Control::Hello {
                    nonce: "ef".repeat(16),
                    access: ExitDestinationPolicy::InternetAndPrivateNetworks
                })
                .is_err()
        );
    }
    #[test]
    fn authenticated_dns_configuration_survives_handshake_but_cannot_change() {
        let mut configuration = network();
        configuration.dns = vec!["192.168.1.1".parse().unwrap()];
        configuration.dns_service = Some(centeral_sdk::vpn::DnsServiceCapability {
            mode: Default::default(),
            resolver_addresses: configuration.dns.clone(),
        });
        let mut host =
            HostNegotiation::new(configuration.clone(), ExitDestinationPolicy::InternetOnly)
                .unwrap();
        let original_peer = peer();
        let mut client =
            ClientNegotiation::new(original_peer.clone(), ExitDestinationPolicy::InternetOnly)
                .unwrap();
        let response = host.handle(client.hello()).unwrap();
        let response = Control::decode(&response.encode().unwrap()).unwrap();
        assert_eq!(
            client
                .accept_configuration(&original_peer, response.clone())
                .unwrap(),
            &configuration
        );
        let mut changed = response;
        if let Control::Configured { network, .. } = &mut changed {
            network.dns = vec!["192.168.1.2".parse().unwrap()];
            network.dns_service = Some(centeral_sdk::vpn::DnsServiceCapability {
                mode: Default::default(),
                resolver_addresses: network.dns.clone(),
            });
        }
        assert!(
            client
                .accept_configuration(&original_peer, changed)
                .is_err()
        );
        let established = host.handle(client.ready().unwrap()).unwrap();
        assert!(
            client
                .confirm_established(&original_peer, &established)
                .is_ok()
        );
        assert_eq!(
            host.selected_access().unwrap(),
            ExitDestinationPolicy::InternetOnly
        );
    }
}

#[cfg(test)]
mod rejection_tests {
    use super::*;

    #[test]
    fn rejected_dns_configuration_cannot_be_acknowledged_as_established() {
        let mut host = HostNegotiation::new(
            ExitNetwork {
                mtu: 1280,
                ipv4: "100.90.0.2".parse().unwrap(),
                ipv6: None,
                dns: vec!["192.168.1.1".parse().unwrap()],
                dns_service: None,
            },
            ExitDestinationPolicy::InternetAndPrivateNetworks,
        )
        .unwrap();
        let nonce = "ef".repeat(16);
        assert!(matches!(
            host.handle(Control::Hello {
                nonce: nonce.clone(),
                access: ExitDestinationPolicy::InternetOnly
            })
            .unwrap(),
            Control::Rejected { .. }
        ));
        assert!(host.handle(Control::Ready { nonce }).is_err());
        assert!(!host.established());
        assert!(host.selected_access().is_err());
    }
}
