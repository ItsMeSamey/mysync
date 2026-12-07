//! Pure prepare/cleanup requirements. Matching this data is never ownership or readiness.
use super::spec::{Result, Role, Spec, prefix_host};
use crate::ip_plan::OwnedLinkName;
use centeral_sdk::subnet::Ipv4Prefix;
use std::net::Ipv4Addr;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressObservation {
    pub address: Ipv4Addr,
    pub link: OwnedLinkName,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteKind {
    Unicast,
    Local,
    Broadcast,
    Other,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteObservation {
    pub prefix: Ipv4Prefix,
    pub link: OwnedLinkName,
    pub table: u32,
    pub kind: RouteKind,
    pub gateway: Option<Ipv4Addr>,
    pub link_scope: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Egress {
    pub link: OwnedLinkName,
    pub source: Ipv4Addr,
}
/// Created by the future native observer, never accepted as wire evidence.
#[derive(Clone, Debug)]
pub struct Observation {
    pub addresses: Vec<AddressObservation>,
    pub routes: Vec<RouteObservation>,
    pub underlays: Vec<Ipv4Addr>,
    pub ordinary_policy_rules: bool,
    pub ipv4_forwarding: bool,
    pub egress: Option<Egress>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExactRoute {
    pub destination: Ipv4Prefix,
    pub link: OwnedLinkName,
    pub preferred_source: Ipv4Addr,
    pub table: u32,
}
/// Exact forwarding scope. This data is neither kernel ownership nor peer authority.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlowScope {
    pub allocation: [u8; 16],
    pub tun: OwnedLinkName,
    pub egress: Egress,
    pub consumer: Ipv4Addr,
    pub prefix: Ipv4Prefix,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouterFirewall {
    pub scope: FlowScope,
    pub denied_local_addresses: Vec<Ipv4Addr>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouterRuleRequirement {
    DropHostInput {
        tun: OwnedLinkName,
    },
    ForwardConsumer {
        scope: FlowScope,
        denied_destinations: Vec<Ipv4Addr>,
    },
    /// Requires current scoped interfaces/addresses and the return connection direction.
    ForwardReturn {
        scope: FlowScope,
        denied_sources: Vec<Ipv4Addr>,
    },
    DropOtherTunForwarding {
        tun: OwnedLinkName,
    },
    /// Postrouting only, for the same permitted outbound tuple; never masquerade.
    ExactSourceNat {
        scope: FlowScope,
        translated_source: Ipv4Addr,
    },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouterFirewallCleanup {
    CloseAdmissionAndKeepDenyBoundary(FlowScope),
    JoinOriginalPacketWorkers(FlowScope),
    DisableOriginalTun(OwnedLinkName),
    RemoveOriginalRouteAndCloseTun(FlowScope),
    ObserveOriginalTunAndRouteAbsent(FlowScope),
    /// Retire only entries captured by this original TUN; no scope-wide/global deletion.
    RetireRecordedOwnedFlows(FlowScope),
    /// Needs the executor's original table-generation receipt, not FlowScope data alone.
    RemoveOriginalFirewall(FlowScope),
}
/// Requirements for the future executor, not nft syntax or proof of kernel resources.
/// All forwarding also requires the existing Spec packet-shape validation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouterFirewallPlan {
    rules: Vec<RouterRuleRequirement>,
    cleanup: Vec<RouterFirewallCleanup>,
}
impl RouterFirewallPlan {
    pub fn rules(&self) -> &[RouterRuleRequirement] {
        &self.rules
    }
    /// Keep the deny boundary through original TUN drain and recorded-flow retirement.
    pub fn cleanup(&self) -> &[RouterFirewallCleanup] {
        &self.cleanup
    }
}
impl RouterFirewall {
    pub fn rule_plan(&self) -> RouterFirewallPlan {
        let scope = &self.scope;
        RouterFirewallPlan {
            rules: vec![
                RouterRuleRequirement::DropHostInput {
                    tun: scope.tun.clone(),
                },
                RouterRuleRequirement::ForwardConsumer {
                    scope: scope.clone(),
                    denied_destinations: self.denied_local_addresses.clone(),
                },
                RouterRuleRequirement::ForwardReturn {
                    scope: scope.clone(),
                    denied_sources: self.denied_local_addresses.clone(),
                },
                RouterRuleRequirement::DropOtherTunForwarding {
                    tun: scope.tun.clone(),
                },
                RouterRuleRequirement::ExactSourceNat {
                    scope: scope.clone(),
                    translated_source: scope.egress.source,
                },
            ],
            cleanup: vec![
                RouterFirewallCleanup::CloseAdmissionAndKeepDenyBoundary(scope.clone()),
                RouterFirewallCleanup::JoinOriginalPacketWorkers(scope.clone()),
                RouterFirewallCleanup::DisableOriginalTun(scope.tun.clone()),
                RouterFirewallCleanup::RemoveOriginalRouteAndCloseTun(scope.clone()),
                RouterFirewallCleanup::ObserveOriginalTunAndRouteAbsent(scope.clone()),
                RouterFirewallCleanup::RetireRecordedOwnedFlows(scope.clone()),
                RouterFirewallCleanup::RemoveOriginalFirewall(scope.clone()),
            ],
        }
    }
    /// Exact proposed translation for a permitted outbound tuple; not a NAT receipt.
    pub fn translated_source(
        &self,
        input: u32,
        output: u32,
        source: Ipv4Addr,
        destination: Ipv4Addr,
    ) -> Option<Ipv4Addr> {
        self.outbound_tuple(input, output, source, destination)
            .then_some(self.scope.egress.source)
    }

    /// Pure tuple comparison; never an executable firewall verdict or receipt.
    pub fn outbound_tuple(
        &self,
        input: u32,
        output: u32,
        source: Ipv4Addr,
        destination: Ipv4Addr,
    ) -> bool {
        input == self.scope.tun.index
            && output == self.scope.egress.link.index
            && source == self.scope.consumer
            && prefix_host(self.scope.prefix, destination)
            && !self.denied_local_addresses.contains(&destination)
    }
    /// A pure scope comparison, not conntrack ownership. State alone grants no forwarding.
    pub fn return_tuple(
        &self,
        observed_scope: &FlowScope,
        input: u32,
        output: u32,
        source: Ipv4Addr,
        destination: Ipv4Addr,
        established_or_related: bool,
    ) -> bool {
        observed_scope == &self.scope
            && established_or_related
            && input == self.scope.egress.link.index
            && output == self.scope.tun.index
            && prefix_host(self.scope.prefix, source)
            && destination == self.scope.consumer
            && !self.denied_local_addresses.contains(&source)
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrepareOperation {
    /// The future root owner must retain the original descriptor before this operation.
    AddressNoPrefixRoute {
        address: Ipv4Addr,
        prefix: u8,
        link: OwnedLinkName,
    },
    AddExclusiveRoute(ExactRoute),
    /// Exact source NAT: scope.consumer -> scope.egress.source, only for the scope tuple.
    InstallOwnedFirewall(RouterFirewall),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivationRequirement {
    OriginalTaskAndCleanupRetained,
    FreshProviderAuthority,
    ExactOriginalDownTun,
    ExactAddressAndRouteReadback,
    CurrentUnderlayAndPolicy,
    ExactEgressAndForwarding,
    OwnedScopedFirewall,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CleanupObligation {
    StopAndJoinOriginalPacketWriter,
    RemoveOnlyOriginalRoute(ExactRoute),
    /// Remove only the original table after TUN drain and exact recorded-flow retirement.
    RemoveOwnedFirewallAfterTunAndRoute(FlowScope),
    CloseOriginalTun(OwnedLinkName),
    ObserveOriginalResourcesAbsent,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    allocation: [u8; 16],
    prepare: Vec<PrepareOperation>,
    before_tun_up: Vec<ActivationRequirement>,
    cleanup: Vec<CleanupObligation>,
}
impl Plan {
    pub fn allocation(&self) -> [u8; 16] {
        self.allocation
    }
    pub fn prepare(&self) -> &[PrepareOperation] {
        &self.prepare
    }
    /// These are unfulfilled requirements, not booleans that authorize activation.
    pub fn before_tun_up(&self) -> &[ActivationRequirement] {
        &self.before_tun_up
    }
    pub fn cleanup(&self) -> &[CleanupObligation] {
        &self.cleanup
    }
    pub fn build(
        spec: &Spec,
        tun: OwnedLinkName,
        observed: &Observation,
        now_ms: u64,
    ) -> Result<Self> {
        spec.check_live(now_ms)?;
        let f = spec.fields();
        if !tun.valid() || !observed.ordinary_policy_rules {
            return Err("Original TUN identity or ordinary route policy unavailable".into());
        }
        if observed
            .addresses
            .iter()
            .any(|a| a.link.index == tun.index || a.link.name == tun.name)
            || observed
                .routes
                .iter()
                .any(|r| r.link.index == tun.index || r.link.name == tun.name)
        {
            return Err("New down TUN already has address or route ownership".into());
        }
        let overlays = [f.local_address, f.consumer_address];
        if observed
            .addresses
            .iter()
            .any(|a| overlays.contains(&a.address))
            || observed
                .underlays
                .iter()
                .any(|a| overlays.contains(a) || f.prefix.contains(*a))
            || observed
                .routes
                .iter()
                .any(|r| r.prefix.length() != 0 && overlays.iter().any(|a| r.prefix.contains(*a)))
        {
            return Err(
                "Subnet overlay address or return route conflicts with another owner".into(),
            );
        }
        let destination = match f.role {
            Role::Consumer => {
                if observed.egress.is_some()
                    || observed
                        .addresses
                        .iter()
                        .any(|a| f.prefix.contains(a.address))
                    || observed
                        .routes
                        .iter()
                        .any(|r| r.prefix.length() != 0 && r.prefix.overlaps(f.prefix))
                {
                    return Err("Consumer prefix conflicts with existing address or route".into());
                }
                f.prefix
            }
            Role::Router => Ipv4Prefix::new(f.consumer_address, 32)
                .map_err(|_| "Invalid original consumer address")?,
        };
        let route = ExactRoute {
            destination,
            link: tun.clone(),
            preferred_source: f.local_address,
            table: 254,
        };
        let mut prepare = vec![
            PrepareOperation::AddressNoPrefixRoute {
                address: f.local_address,
                prefix: 32,
                link: tun.clone(),
            },
            PrepareOperation::AddExclusiveRoute(route.clone()),
        ];
        let mut before_tun_up = vec![
            ActivationRequirement::OriginalTaskAndCleanupRetained,
            ActivationRequirement::FreshProviderAuthority,
            ActivationRequirement::ExactOriginalDownTun,
            ActivationRequirement::ExactAddressAndRouteReadback,
            ActivationRequirement::CurrentUnderlayAndPolicy,
        ];
        let mut cleanup = vec![CleanupObligation::StopAndJoinOriginalPacketWriter];
        let mut router_scope = None;
        if f.role == Role::Router {
            let egress = observed
                .egress
                .as_ref()
                .ok_or("Original router egress unavailable")?;
            if !observed.ipv4_forwarding
                || !egress.link.valid()
                || egress.link.index == tun.index
                || egress.link.name == tun.name
                || !observed
                    .addresses
                    .iter()
                    .any(|a| a.address == egress.source && a.link == egress.link)
                || overlays.contains(&egress.source)
            {
                return Err("Router needs existing forwarding and exact egress address".into());
            }
            let covering: Vec<_> = observed
                .routes
                .iter()
                .filter(|r| {
                    r.kind == RouteKind::Unicast
                        && r.table == 254
                        && r.link_scope
                        && r.gateway.is_none()
                        && r.link == egress.link
                        && r.prefix.length() != 0
                        && r.prefix.length() <= f.prefix.length()
                        && r.prefix.contains(f.prefix.network())
                        && r.prefix.contains(egress.source)
                })
                .collect();
            if covering.len() != 1 {
                return Err("Whole subnet lacks one direct egress coverage route".into());
            }
            let cover = covering[0];
            for r in &observed.routes {
                if r.prefix.length() == 0 || !r.prefix.overlaps(f.prefix) || r == cover {
                    continue;
                }
                // Ordinary local/broadcast routes of this same connected interface stay untouched.
                let ordinary_local = r.table == 255
                    && r.link == egress.link
                    && r.gateway.is_none()
                    && match r.kind {
                        RouteKind::Local => {
                            r.prefix.length() == 32
                                && observed.addresses.iter().any(|a| {
                                    a.address == r.prefix.network() && a.link == egress.link
                                })
                        }
                        RouteKind::Broadcast => {
                            r.prefix.length() == 32
                                && broadcast_edge(cover.prefix, r.prefix.network())
                        }
                        _ => false,
                    };
                if !ordinary_local {
                    return Err("Router prefix has conflicting or ambiguous route coverage".into());
                }
            }
            let scope = FlowScope {
                allocation: f.allocation,
                tun: tun.clone(),
                egress: egress.clone(),
                consumer: f.consumer_address,
                prefix: f.prefix,
            };
            prepare.push(PrepareOperation::InstallOwnedFirewall(RouterFirewall {
                scope: scope.clone(),
                denied_local_addresses: observed.addresses.iter().map(|a| a.address).collect(),
            }));
            before_tun_up.extend([
                ActivationRequirement::ExactEgressAndForwarding,
                ActivationRequirement::OwnedScopedFirewall,
            ]);
            router_scope = Some(scope);
        }
        cleanup.extend([
            CleanupObligation::RemoveOnlyOriginalRoute(route),
            CleanupObligation::CloseOriginalTun(tun),
            CleanupObligation::ObserveOriginalResourcesAbsent,
        ]);
        if let Some(scope) = router_scope {
            cleanup.push(CleanupObligation::RemoveOwnedFirewallAfterTunAndRoute(
                scope,
            ));
        }
        Ok(Self {
            allocation: f.allocation,
            prepare,
            before_tun_up,
            cleanup,
        })
    }
}
fn broadcast_edge(prefix: Ipv4Prefix, address: Ipv4Addr) -> bool {
    if prefix.length() >= 31 {
        return false;
    }
    let first = u32::from(prefix.network());
    let last = first | (u32::MAX >> prefix.length());
    u32::from(address) == first || u32::from(address) == last
}
