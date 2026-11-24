//! An exact mutation plan, not route ownership or permission to execute it.
use super::spec::{MeshLeaseSpec, Result};
use std::net::Ipv4Addr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Prefix {
    address: Ipv4Addr,
    bits: u8,
}
impl Prefix {
    pub(crate) fn new(address: Ipv4Addr, bits: u8) -> Result<Self> {
        if bits > 32 {
            return Err("invalid IPv4 prefix".into());
        }
        let mask = if bits == 0 {
            0
        } else {
            u32::MAX << (32 - bits)
        };
        if u32::from(address) & !mask != 0 {
            return Err("noncanonical IPv4 prefix".into());
        }
        Ok(Self { address, bits })
    }
    fn contains(self, address: Ipv4Addr) -> bool {
        let mask = if self.bits == 0 {
            0
        } else {
            u32::MAX << (32 - self.bits)
        };
        u32::from(address) & mask == u32::from(self.address)
    }
}
/// The native executor must obtain this from bounded all-table/address/rule observations.
/// No wire decoder accepts it from an unprivileged caller as evidence.
pub(crate) struct RouteObservation {
    pub addresses: Vec<Ipv4Addr>,
    pub routes: Vec<Prefix>,
    pub ordinary_policy_rules: bool,
    pub underlay_destinations: Vec<Ipv4Addr>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HostRoutePlan {
    local_address: Ipv4Addr,
    peer_destination: Ipv4Addr,
    mtu: u16,
}
impl HostRoutePlan {
    pub(crate) fn local(&self) -> Ipv4Addr {
        self.local_address
    }
    pub(crate) fn peer(&self) -> Ipv4Addr {
        self.peer_destination
    }
    pub(crate) fn mtu(&self) -> u16 {
        self.mtu
    }
    pub(crate) fn prefix(&self) -> u8 {
        32
    }
    pub(crate) fn no_prefix_route(&self) -> bool {
        true
    }
    pub(crate) fn prepare(spec: &MeshLeaseSpec, observed: &RouteObservation) -> Result<Self> {
        let fields = spec.fields();
        if !observed.ordinary_policy_rules {
            return Err("mesh first slice cannot adopt existing policy routing".into());
        }
        if observed
            .addresses
            .iter()
            .any(|address| *address == fields.local || *address == fields.peer)
            || observed
                .underlay_destinations
                .iter()
                .any(|address| *address == fields.local || *address == fields.peer)
            || observed.routes.iter().any(|prefix| {
                prefix.bits != 0 && (prefix.contains(fields.local) || prefix.contains(fields.peer))
            })
        {
            return Err(
                "mesh host address/route conflicts with an existing owner or underlay".into(),
            );
        }
        Ok(Self {
            local_address: fields.local,
            peer_destination: fields.peer,
            mtu: fields.mtu,
        })
    }
}
// No commands, table IDs, DNS, NAT, default routes or replace/adoption operations here.
// Executor must bind this plan to its original TUN and recheck after exclusive adds.
