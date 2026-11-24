//! Bounded comparison data, not a restored Provider capability or permission to launch.
use centeral_sdk::subnet::Ipv4Prefix;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr};

pub const FAMILY: &str = "centeral.mesh.subnet.helper.v1";
pub const MTU: u16 = 1280;
const MAX_SPEC: usize = 4096;
pub type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Consumer,
    Router,
}

/// Direction on the authenticated subnet link, independent of the local role.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketDirection {
    ConsumerToRouter,
    RouterToConsumer,
}
/// Local TUN operation. Reading a router TUN observes a return packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TunDirection {
    ReadFromTun,
    WriteToTun,
}
impl Role {
    pub fn packet_direction(self, operation: TunDirection) -> PacketDirection {
        match (self, operation) {
            (Self::Consumer, TunDirection::ReadFromTun)
            | (Self::Router, TunDirection::WriteToTun) => PacketDirection::ConsumerToRouter,
            (Self::Router, TunDirection::ReadFromTun)
            | (Self::Consumer, TunDirection::WriteToTun) => PacketDirection::RouterToConsumer,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fields {
    pub family: String,
    pub allocation: [u8; 16],
    pub role: Role,
    pub account: [u8; 32],
    pub local_device: [u8; 32],
    pub remote_device: [u8; 32],
    pub provider_instance: [u8; 16],
    pub session: String,
    pub generation: u64,
    pub local_address: Ipv4Addr,
    pub consumer_address: Ipv4Addr,
    pub prefix: Ipv4Prefix,
    pub mtu: u16,
    pub grant_revision: u64,
    pub publication_revision: u64,
    pub expires_at_ms: u64,
    /// Current Provider transport endpoints, not complete interface/route evidence.
    pub underlays: Vec<IpAddr>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spec(Fields);
impl Spec {
    pub fn new(fields: Fields) -> Result<Self> {
        if fields.family != FAMILY
            || fields.allocation == [0; 16]
            || fields.account == [0; 32]
            || fields.local_device == [0; 32]
            || fields.remote_device == [0; 32]
            || fields.local_device == fields.remote_device
            || fields.provider_instance == [0; 16]
            || fields.generation == 0
            || fields.grant_revision == 0
            || fields.publication_revision == 0
            || fields.expires_at_ms == 0
            || fields.mtu != MTU
            || fields.session.is_empty()
            || fields.session.len() > 256
            || fields.session.chars().any(char::is_control)
            || !mesh_address(fields.local_address)
            || !mesh_address(fields.consumer_address)
            || (fields.role == Role::Consumer) != (fields.local_address == fields.consumer_address)
        {
            return Err("Invalid original subnet native comparison".into());
        }
        if fields.underlays.is_empty()
            || fields.underlays.len() > 128
            || fields
                .underlays
                .iter()
                .any(|ip| ip.is_unspecified() || ip.is_multicast())
            || fields
                .underlays
                .iter()
                .enumerate()
                .any(|(index, ip)| fields.underlays[..index].contains(ip))
            || fields.underlays.iter().any(|ip| match ip {
                IpAddr::V4(ip) => {
                    *ip == fields.local_address
                        || *ip == fields.consumer_address
                        || fields.prefix.contains(*ip)
                }
                IpAddr::V6(_) => false,
            })
        {
            return Err(
                "Original subnet underlay endpoints missing, repeated or overlapping".into(),
            );
        }
        fields
            .prefix
            .validate_subnet(&[])
            .map_err(|_| "Invalid subnet native prefix")?;
        if fields.prefix.contains(fields.local_address)
            || fields.prefix.contains(fields.consumer_address)
        {
            return Err("Subnet prefix overlaps original overlay address".into());
        }
        Ok(Self(fields))
    }
    pub fn fields(&self) -> &Fields {
        &self.0
    }
    pub fn check_live(&self, now_ms: u64) -> Result<()> {
        if now_ms >= self.0.expires_at_ms {
            return Err("Original subnet agreement expired".into());
        }
        Ok(())
    }
    pub fn encode(&self) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(&self.0).map_err(|error| error.to_string())?;
        if bytes.len() > MAX_SPEC {
            return Err("Subnet native comparison exceeds bound".into());
        }
        Ok(bytes)
    }
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_SPEC {
            return Err("Subnet native comparison exceeds bound".into());
        }
        Self::new(serde_json::from_slice(bytes).map_err(|error| error.to_string())?)
    }
    /// Matches the separate subnet packet contract, not the endpoint-v1 byte filter.
    /// This does not replace current Provider authority or kernel-side admission checks.
    pub fn packet(&self, bytes: &[u8], consumer_to_router: bool) -> Result<()> {
        self.packet_in_direction(
            bytes,
            if consumer_to_router {
                PacketDirection::ConsumerToRouter
            } else {
                PacketDirection::RouterToConsumer
            },
        )
    }
    /// Pure packet validation; does not enable a TUN or authorize an OS write.
    pub fn packet_for_tun(&self, bytes: &[u8], operation: TunDirection) -> Result<()> {
        self.packet_in_direction(bytes, self.0.role.packet_direction(operation))
    }
    pub fn packet_in_direction(&self, bytes: &[u8], direction: PacketDirection) -> Result<()> {
        if !(20..=usize::from(MTU)).contains(&bytes.len())
            || bytes[0] != 0x45
            || usize::from(u16::from_be_bytes([bytes[2], bytes[3]])) != bytes.len()
            || u16::from_be_bytes([bytes[6], bytes[7]]) & 0xbfff != 0
            || bytes[8] == 0
            || !matches!(bytes[9], 1 | 6 | 17)
        {
            return Err("Unsupported subnet IPv4 shape".into());
        }
        let mut sum = bytes[..20]
            .as_chunks::<2>()
            .0
            .iter()
            .fold(0u32, |sum, pair| {
                sum + u32::from(u16::from_be_bytes([pair[0], pair[1]]))
            });
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        if sum != 0xffff {
            return Err("Subnet IPv4 checksum differs".into());
        }
        let source = Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]);
        let destination = Ipv4Addr::new(bytes[16], bytes[17], bytes[18], bytes[19]);
        let allowed = if direction == PacketDirection::ConsumerToRouter {
            source == self.0.consumer_address && prefix_host(self.0.prefix, destination)
        } else {
            prefix_host(self.0.prefix, source) && destination == self.0.consumer_address
        };
        if !allowed {
            return Err("Packet outside original directional subnet grant".into());
        }
        Ok(())
    }
}
fn mesh_address(address: Ipv4Addr) -> bool {
    let octets = address.octets();
    octets[0] == 100 && (64..=127).contains(&octets[1])
}
pub(crate) fn prefix_host(prefix: Ipv4Prefix, address: Ipv4Addr) -> bool {
    if !prefix.contains(address) {
        return false;
    }
    if prefix.length() >= 31 {
        return true;
    }
    let network = u32::from(prefix.network());
    let mask = u32::MAX >> prefix.length();
    u32::from(address) != network && u32::from(address) != (network | mask)
}
