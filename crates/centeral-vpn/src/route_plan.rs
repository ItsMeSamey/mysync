//! Pure Linux client lease plan. It performs no routing, DNS, firewall or device operation.
//! A plan is not authorization, a socket-coverage proof, or an installed network lease.
#![forbid(unsafe_code)]

use centeral_sdk::vpn::ExitNetwork;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AllocatedPolicyIdentity {
    pub table: u32,
    pub rule_priority: u32,
    pub transport_mark: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> ClientRoutePlan {
        ClientRoutePlan::new(
            &ExitNetwork {
                mtu: 1280,
                ipv4: Ipv4Addr::new(100, 90, 0, 2),
                ipv6: None,
                dns: vec![Ipv4Addr::new(1, 1, 1, 1).into()],
                dns_service: None,
            },
            AllocatedPolicyIdentity {
                table: 50000,
                rule_priority: 10000,
                transport_mark: 50000,
            },
            19,
        )
        .expect("valid owned plan")
    }

    #[test]
    fn lost_transport_retains_both_family_interception_until_explicit_disable() {
        let mut unsupported = ExitNetwork {
            mtu: 1280,
            ipv4: Ipv4Addr::new(100, 90, 0, 2),
            ipv6: Some("fd90::2".parse().unwrap()),
            dns: vec![Ipv4Addr::new(1, 1, 1, 1).into()],
            dns_service: None,
        };
        let policy = AllocatedPolicyIdentity {
            table: 50000,
            rule_priority: 10000,
            transport_mark: 50000,
        };
        let dual = ClientRoutePlan::new(&unsupported, policy, 19).unwrap();
        let dual_loss = dual.disconnect_operations(DisconnectIntent::TransportLost);
        assert_eq!(dual_loss.len(), 2);
        assert!(matches!(
            dual_loss[0],
            RouteOperation::RemoveExactInterfaceDefault {
                family: Family::Ipv4,
                ..
            }
        ));
        assert!(matches!(
            dual_loss[1],
            RouteOperation::RemoveExactInterfaceDefault {
                family: Family::Ipv6,
                ..
            }
        ));
        let dual_disable = dual.disconnect_operations(DisconnectIntent::DisableRequested);
        assert_eq!(dual_disable.len(), 6);
        assert_eq!(
            dual.install
                .iter()
                .filter(|operation| matches!(
                    operation,
                    RouteOperation::AddUnreachableDefault { .. }
                ))
                .count(),
            2
        );
        unsupported
            .dns
            .push("2606:4700:4700::1111".parse().unwrap());
        let with_dns = ClientRoutePlan::new(&unsupported, policy, 19).unwrap();
        assert_eq!(with_dns.dns, unsupported.dns);
        assert_eq!(with_dns.client_ipv6, unsupported.ipv6);
        unsupported.dns.pop();
        unsupported.ipv6 = None;
        assert!(ClientRoutePlan::new(&unsupported, policy, 19).is_ok());
        let plan = plan();
        let loss = plan.disconnect_operations(DisconnectIntent::TransportLost);
        assert!(matches!(
            loss.as_slice(),
            [RouteOperation::RemoveExactInterfaceDefault {
                family: Family::Ipv4,
                interface_index: 19,
                ..
            }]
        ));
        let disable = plan.disconnect_operations(DisconnectIntent::DisableRequested);
        assert!(disable.iter().any(|operation| matches!(
            operation,
            RouteOperation::RemoveExactUnmarkedRule {
                family: Family::Ipv4,
                ..
            }
        )));
        assert!(disable.iter().any(|operation| matches!(
            operation,
            RouteOperation::RemoveExactUnmarkedRule {
                family: Family::Ipv6,
                ..
            }
        )));
        assert!(
            !plan.install.iter().any(|operation| matches!(
                operation,
                RouteOperation::RemoveExactUnmarkedRule { .. }
            ))
        );
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClientRoutePlan {
    pub policy: AllocatedPolicyIdentity,
    pub interface_index: u32,
    pub client_address: Ipv4Addr,
    pub client_ipv6: Option<Ipv6Addr>,
    pub mtu: u16,
    pub dns: Vec<IpAddr>,
    pub install: Vec<RouteOperation>,
    disable: Vec<RouteOperation>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DisconnectIntent {
    /// Stop forwarding while preserving the user's enabled VPN and its failure routes.
    TransportLost,
    /// Explicit Stop/logout/app closure restores ordinary routing after owned shutdown.
    DisableRequested,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RouteOperation {
    /// A persistent failure route survives automatic deletion of a dead TUN's interface route.
    AddUnreachableDefault {
        family: Family,
        table: u32,
        metric: u32,
    },
    AddInterfaceDefault {
        family: Family,
        table: u32,
        interface_index: u32,
        metric: u32,
    },
    /// Local-table priority 0 is retained. This rule must follow local and precede main/default.
    AddUnmarkedRule {
        family: Family,
        table: u32,
        priority: u32,
        except_mark: u32,
    },
    RemoveExactUnmarkedRule {
        family: Family,
        table: u32,
        priority: u32,
        except_mark: u32,
    },
    RemoveExactInterfaceDefault {
        family: Family,
        table: u32,
        interface_index: u32,
        metric: u32,
    },
    RemoveExactUnreachableDefault {
        family: Family,
        table: u32,
        metric: u32,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Family {
    Ipv4,
    Ipv6,
}

impl ClientRoutePlan {
    /// `policy` is allocated by the normally authorized helper, never supplied by the peer/UI.
    /// The helper must verify the exact policy slots/tables are free, reject unknown competing
    /// routing rules, and retain a live complete transport-socket exclusion owner before apply.
    pub fn new(
        network: &ExitNetwork,
        policy: AllocatedPolicyIdentity,
        interface_index: u32,
    ) -> Result<Self, String> {
        network.validate().map_err(|error| error.to_string())?;
        if interface_index == 0
            || policy.table < 256
            || policy.table == u32::MAX
            || !(1..32766).contains(&policy.rule_priority)
            || policy.transport_mark == 0
        {
            return Err("Invalid helper-owned client policy identity".into());
        }
        let dns = network.dns.clone();
        let mut install = Vec::new();
        let mut remove = Vec::new();
        for family in [Family::Ipv4, Family::Ipv6] {
            install.push(RouteOperation::AddUnreachableDefault {
                family,
                table: policy.table,
                metric: 32760,
            });
        }
        let forwarding_families = [Some(Family::Ipv4), network.ipv6.map(|_| Family::Ipv6)];
        for family in forwarding_families.into_iter().flatten() {
            install.push(RouteOperation::AddInterfaceDefault {
                family,
                table: policy.table,
                interface_index,
                metric: 10,
            });
        }
        for family in [Family::Ipv4, Family::Ipv6] {
            install.push(RouteOperation::AddUnmarkedRule {
                family,
                table: policy.table,
                priority: policy.rule_priority,
                except_mark: policy.transport_mark,
            });
            // Remove only a read-back identity match. Never flush a table or family of rules.
            remove.push(RouteOperation::RemoveExactUnmarkedRule {
                family,
                table: policy.table,
                priority: policy.rule_priority,
                except_mark: policy.transport_mark,
            });
        }
        for family in forwarding_families.into_iter().flatten() {
            remove.push(RouteOperation::RemoveExactInterfaceDefault {
                family,
                table: policy.table,
                interface_index,
                metric: 10,
            });
        }
        for family in [Family::Ipv4, Family::Ipv6] {
            remove.push(RouteOperation::RemoveExactUnreachableDefault {
                family,
                table: policy.table,
                metric: 32760,
            });
        }
        Ok(Self {
            policy,
            interface_index,
            client_address: network.ipv4,
            client_ipv6: network.ipv6,
            mtu: network.mtu,
            dns,
            install,
            disable: remove,
        })
    }

    pub fn disconnect_operations(&self, intent: DisconnectIntent) -> Vec<RouteOperation> {
        match intent {
            DisconnectIntent::DisableRequested => self.disable.clone(),
            DisconnectIntent::TransportLost => self
                .disable
                .iter()
                .filter(|operation| {
                    matches!(
                        operation,
                        RouteOperation::RemoveExactInterfaceDefault { .. }
                    )
                })
                .cloned()
                .collect(),
        }
    }
}
