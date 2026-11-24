//! Factual provenance for a selected authenticated local-address candidate.
//!
//! Matching an interface subnet is selection evidence, not proof of a physical
//! LAN: routing policy or a tunnel can still carry the observed UDP endpoint.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use libudx::{UdxRouteSnapshot, UdxStreamControl};

/// Metadata from the exact authenticated candidate that established this route.
///
/// This does not classify the physical network, measure throughput, or prove
/// which interface the operating system ultimately used to send packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SelectedRouteObservation {
    endpoint: SocketAddr,
    local_address: Ipv4Addr,
    netmask: Ipv4Addr,
    prefix_len: u8,
    interface_index: Option<u32>,
    revision: u64,
}

impl SelectedRouteObservation {
    /// Current UDP endpoint matched to the successfully selected candidate.
    pub fn endpoint(&self) -> SocketAddr {
        self.endpoint
    }
    /// Address present on a local interface when the candidate was selected.
    pub fn local_address(&self) -> Ipv4Addr {
        self.local_address
    }
    /// Actual interface mask used for candidate selection.
    pub fn netmask(&self) -> Ipv4Addr {
        self.netmask
    }
    /// Prefix length of that contiguous, nonzero IPv4 mask.
    pub fn prefix_len(&self) -> u8 {
        self.prefix_len
    }
    /// OS interface index observed at selection, where available.
    pub fn interface_index(&self) -> Option<u32> {
        self.interface_index
    }
    /// Revision within this connection's UDX stream, not a global identifier.
    pub fn revision(&self) -> u64 {
        self.revision
    }
}

/// Private evidence derived from an authenticated advertised endpoint plus an
/// actual local interface/netmask match. Never construct from an IP-range guess.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LocalCandidateEvidence {
    pub(crate) endpoint: SocketAddr,
    pub(crate) local_address: Ipv4Addr,
    pub(crate) netmask: Ipv4Addr,
    pub(crate) prefix_len: u8,
    pub(crate) interface_index: Option<u32>,
}

impl LocalCandidateEvidence {
    fn observation(self, revision: u64) -> Option<SelectedRouteObservation> {
        let SocketAddr::V4(endpoint) = self.endpoint else {
            return None;
        };
        let mask = u32::from(self.netmask);
        if self.prefix_len == 0
            || self.prefix_len > 32
            || mask != u32::MAX.checked_shl(u32::from(32 - self.prefix_len))?
            || (u32::from(*endpoint.ip()) & mask) != (u32::from(self.local_address) & mask)
        {
            return None;
        }
        Some(SelectedRouteObservation {
            endpoint: self.endpoint,
            local_address: self.local_address,
            netmask: self.netmask,
            prefix_len: self.prefix_len,
            interface_index: self.interface_index,
            revision,
        })
    }
}

#[derive(Default)]
pub(crate) struct RouteObservationState {
    selected: Mutex<Option<(UdxRouteSnapshot, SelectedRouteObservation)>>,
}

/// Cloneable view of candidate evidence for one encrypted connection.
///
/// A snapshot disappears when the connection closes or the active UDX route
/// changes. Reconnecting creates a separate handle/state. No payloads are held.
#[derive(Clone)]
pub struct PeerRouteObservationHandle {
    control: UdxStreamControl,
    state: Arc<RouteObservationState>,
}

impl PeerRouteObservationHandle {
    pub(crate) fn new(control: UdxStreamControl, state: Arc<RouteObservationState>) -> Self {
        Self { control, state }
    }

    /// Return evidence only while its exact stream, revision and endpoint remain
    /// current. This is an instantaneous observation, not a route reservation.
    pub fn snapshot(&self) -> Option<SelectedRouteObservation> {
        let current = self.control.route_snapshot()?;
        let selected = self
            .state
            .selected
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (bound, observation) = selected.as_ref()?;
        if !current.same_route(bound) {
            return None;
        }
        // Recheck after reading the shared evidence so a concurrent commit cannot
        // pair the old endpoint with a newly published provenance record.
        let after = self.control.route_snapshot()?;
        after.same_route(bound).then_some(*observation)
    }

    /// Only the authenticated HyperDHT completion path may publish provenance;
    /// a DHT ping or staged (uncommitted) UDX route is insufficient.
    pub(crate) fn publish_committed(
        &self,
        committed: UdxRouteSnapshot,
        evidence: LocalCandidateEvidence,
    ) -> bool {
        if committed.remote_addr() != evidence.endpoint {
            return false;
        }
        let Some(observation) = evidence.observation(committed.revision()) else {
            return false;
        };
        let Some(current) = self.control.route_snapshot() else {
            return false;
        };
        if !current.same_route(&committed) {
            return false;
        }
        let mut selected = self
            .state
            .selected
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(current) = self.control.route_snapshot() else {
            return false;
        };
        if !current.same_route(&committed) {
            return false;
        }
        *selected = Some((committed, observation));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn evidence() -> LocalCandidateEvidence {
        LocalCandidateEvidence {
            endpoint: "192.168.1.8:4242".parse().unwrap(),
            local_address: Ipv4Addr::new(192, 168, 1, 7),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            prefix_len: 24,
            interface_index: Some(5),
        }
    }

    #[test]
    fn selection_metadata_is_not_inferred_from_private_address() {
        let valid = evidence().observation(3).unwrap();
        assert_eq!(valid.local_address(), Ipv4Addr::new(192, 168, 1, 7));
        assert_eq!(valid.interface_index(), Some(5));
        let mut mismatch = evidence();
        mismatch.local_address = Ipv4Addr::new(192, 168, 2, 7);
        assert!(mismatch.observation(3).is_none());
        mismatch = evidence();
        mismatch.netmask = Ipv4Addr::new(255, 0, 255, 0);
        assert!(mismatch.observation(3).is_none());
        mismatch = evidence();
        mismatch.prefix_len = 0;
        assert!(mismatch.observation(3).is_none());
        mismatch = evidence();
        mismatch.endpoint = "[::1]:4242".parse().unwrap();
        assert!(mismatch.observation(3).is_none());
    }
}
