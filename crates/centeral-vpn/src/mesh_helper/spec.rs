//! Comparison data for the host-only helper role, never an account capability.
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

// Standalone test codec; the live bounded Frame codec validates through new().
#[cfg(test)]
pub(crate) const MAX_SPEC: usize = 4096;
pub(crate) const MAX_PENDING: usize = 32;
pub(crate) type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecFields {
    pub version: u8,
    pub host_lease: [u8; 16],
    pub grant_sequence: u64,
    pub lease: [u8; 16],
    pub account: [u8; 32],
    pub local_device: [u8; 32],
    pub peer_device: [u8; 32],
    pub provider_instance: [u8; 16],
    pub session: String,
    pub generation: u64,
    pub policy_revision: u64,
    pub agreement_digest: [u8; 32],
    pub local: Ipv4Addr,
    pub peer: Ipv4Addr,
    pub mtu: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MeshLeaseSpec(SpecFields);
impl MeshLeaseSpec {
    pub(crate) fn new(fields: SpecFields) -> Result<Self> {
        if fields.version != 1
            || fields.host_lease == [0; 16]
            || fields.grant_sequence == 0
            || fields.lease == [0; 16]
            || fields.account == [0; 32]
            || fields.local_device == [0; 32]
            || fields.peer_device == [0; 32]
            || fields.local_device == fields.peer_device
            || fields.provider_instance == [0; 16]
            || fields.agreement_digest == [0; 32]
            || fields.generation == 0
            || fields.policy_revision == 0
            || fields.session.is_empty()
            || fields.session.len() > 256
            || fields.session.chars().any(char::is_control)
            || fields.local == fields.peer
            || !mesh_address(fields.local)
            || !mesh_address(fields.peer)
            || !(576..=1280).contains(&fields.mtu)
        {
            return Err("invalid exact host-only mesh binding".into());
        }
        Ok(Self(fields))
    }
    #[cfg(test)]
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_SPEC {
            return Err("mesh binding exceeds bound".into());
        }
        Self::new(serde_json::from_slice(bytes).map_err(|e| e.to_string())?)
    }
    #[cfg(test)]
    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(&self.0).map_err(|e| e.to_string())?;
        if bytes.len() > MAX_SPEC {
            return Err("mesh binding exceeds bound".into());
        }
        Ok(bytes)
    }
    pub(crate) fn fields(&self) -> &SpecFields {
        &self.0
    }
    pub(crate) fn binding(&self) -> PeerBinding {
        PeerBinding {
            host: self.0.host_lease,
            sequence: self.0.grant_sequence,
            lease: self.0.lease,
        }
    }
    /// Call only after the Provider's live authority admission. This is an endpoint filter.
    pub(crate) fn packet(&self, bytes: &[u8], incoming: bool) -> Result<()> {
        if bytes.len() < 20 || bytes.len() > usize::from(self.0.mtu) || bytes[0] >> 4 != 4 {
            return Err("invalid mesh IPv4 packet".into());
        }
        let header = usize::from(bytes[0] & 15) * 4;
        let length = usize::from(u16::from_be_bytes([bytes[2], bytes[3]]));
        let source = Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]);
        let destination = Ipv4Addr::new(bytes[16], bytes[17], bytes[18], bytes[19]);
        let (expected_source, expected_destination) = if incoming {
            (self.0.peer, self.0.local)
        } else {
            (self.0.local, self.0.peer)
        };
        if header < 20
            || header > bytes.len()
            || length != bytes.len()
            || source != expected_source
            || destination != expected_destination
        {
            return Err("packet does not match exact mesh endpoints/length".into());
        }
        Ok(())
    }
}
fn mesh_address(value: Ipv4Addr) -> bool {
    let octets = value.octets();
    octets[0] == 100 && (64..=127).contains(&octets[1])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PeerBinding {
    pub host: [u8; 16],
    pub sequence: u64,
    pub lease: [u8; 16],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostFields {
    pub version: u8,
    pub lease: [u8; 16],
    pub account: [u8; 32],
    pub local_device: [u8; 32],
    pub provider_instance: [u8; 16],
    pub local: Ipv4Addr,
    pub mtu: u16,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HostBinding(HostFields);
impl HostBinding {
    pub(crate) fn new(fields: HostFields) -> Result<Self> {
        if fields.version != 1
            || fields.lease == [0; 16]
            || fields.account == [0; 32]
            || fields.local_device == [0; 32]
            || fields.provider_instance == [0; 16]
            || !mesh_address(fields.local)
            || !(576..=1280).contains(&fields.mtu)
        {
            return Err("invalid mesh host binding".into());
        }
        Ok(Self(fields))
    }
    pub(crate) fn fields(&self) -> &HostFields {
        &self.0
    }
    pub(crate) fn accepts(&self, peer: &MeshLeaseSpec) -> bool {
        let peer = peer.fields();
        peer.host_lease == self.0.lease
            && peer.account == self.0.account
            && peer.local_device == self.0.local_device
            && peer.provider_instance == self.0.provider_instance
            && peer.local == self.0.local
            && peer.mtu <= self.0.mtu
    }
}
