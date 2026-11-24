//! Bounded Linux IPv4 conntrack exact-delete wire codec, without sockets or authority.
//!
//! The caller must separately establish that the original observed entry belongs to
//! its retained allocation. A tuple, zone or entry ID alone does not establish that.
//! Neither an ACK nor ENOENT authorizes releasing routes, marks or retained cleanup.
//! The retained router owner supplies its observed flow identity separately;
//! this codec does not establish that ownership or a kernel drain boundary.

use std::net::Ipv4Addr;
use std::num::NonZeroU32;

const HEADER: usize = 16;
const CT_DELETE: u16 = 0x102;
const REQUEST_ACK: u16 = 5;
const NESTED: u16 = 0x8000;
const CAPPED: u16 = 0x100;
const MAX_REQUEST: usize = 96;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OriginalTransport {
    Tcp { source: u16, destination: u16 },
    Udp { source: u16, destination: u16 },
    Icmp { id: u16, kind: u8, code: u8 },
}

/// Comparison data, NOT a verified ownership capability. Only default-direction
/// zones are supported; directional zones need a separate observation contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeleteIdentity {
    pub original_source: Ipv4Addr,
    pub original_destination: Ipv4Addr,
    pub original_transport: OriginalTransport,
    pub zone: u16,
    /// Preserve the four CTA_ID payload bytes from the original kernel observation.
    /// Linux dumps and compares this ID without a host/network endian conversion.
    pub entry_id_wire: [u8; 4],
}

/// Exact observed reply tuple, for entries that may only be indexed in the reply
/// direction after a confirmation clash. This is still not ownership authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReplyDeleteIdentity {
    pub source: Ipv4Addr,
    pub destination: Ipv4Addr,
    pub transport: OriginalTransport,
    pub zone: u16,
    pub entry_id_wire: [u8; 4],
}

/// Retain this exact request until its reply is correlated. The socket owner
/// must allocate a fresh sequence on its own port and retain that socket generation.
#[derive(Debug)]
pub struct ExactDeleteRequest {
    bytes: Vec<u8>,
    sequence: NonZeroU32,
    port: NonZeroU32,
}

pub(crate) struct ExactReplyObservationRequest(ExactDeleteRequest);
impl ExactReplyObservationRequest {
    pub(crate) fn encode(
        identity: ReplyDeleteIdentity,
        sequence: NonZeroU32,
        port: NonZeroU32,
    ) -> Self {
        let mut request = ExactDeleteRequest::encode_reply(identity, sequence, port);
        request.bytes[4..6].copy_from_slice(&0x101u16.to_ne_bytes()); // IPCTNL_MSG_CT_GET
        request.bytes[6..8].copy_from_slice(&1u16.to_ne_bytes()); // REQUEST; errors still reply.
        Self(request)
    }
    pub(crate) fn bytes(&self) -> &[u8] {
        self.0.bytes()
    }
    pub(crate) fn sequence(&self) -> u32 {
        self.0.sequence.get()
    }
    pub(crate) fn port(&self) -> u32 {
        self.0.port.get()
    }
    pub(crate) fn parse_error(
        &self,
        bytes: &[u8],
        sender_port: u32,
        sender_groups: u32,
        truncated: bool,
    ) -> Result<DeleteAck, AckError> {
        self.0
            .parse_ack(bytes, sender_port, sender_groups, truncated)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteAck {
    /// Kernel accepted this exact request, not a proof that all owned flows are absent.
    Acknowledged,
    /// No matching tuple+ID at lookup; no broad absence or release authorization.
    NoMatchingEntry,
    Rejected {
        errno: u16,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AckError {
    NonKernelSender,
    Truncated,
    InvalidFrame,
    UnsupportedFlags,
    WrongRequest,
    InvalidErrno,
}

impl ExactDeleteRequest {
    pub fn encode(identity: DeleteIdentity, sequence: NonZeroU32, port: NonZeroU32) -> Self {
        Self::encode_selected(identity, sequence, port, 1)
    }

    pub(crate) fn encode_reply(
        identity: ReplyDeleteIdentity,
        sequence: NonZeroU32,
        port: NonZeroU32,
    ) -> Self {
        Self::encode_selected(
            DeleteIdentity {
                original_source: identity.source,
                original_destination: identity.destination,
                original_transport: identity.transport,
                zone: identity.zone,
                entry_id_wire: identity.entry_id_wire,
            },
            sequence,
            port,
            2,
        )
    }

    fn encode_selected(
        identity: DeleteIdentity,
        sequence: NonZeroU32,
        port: NonZeroU32,
        tuple_attribute: u16,
    ) -> Self {
        let mut ip = Vec::new();
        attribute(&mut ip, 1, &identity.original_source.octets());
        attribute(&mut ip, 2, &identity.original_destination.octets());
        let mut protocol = Vec::new();
        let (number, ports) = match identity.original_transport {
            OriginalTransport::Tcp {
                source,
                destination,
            } => (6, Some((source, destination))),
            OriginalTransport::Udp {
                source,
                destination,
            } => (17, Some((source, destination))),
            OriginalTransport::Icmp { .. } => (1, None),
        };
        attribute(&mut protocol, 1, &[number]);
        if let Some((source, destination)) = ports {
            attribute(&mut protocol, 2, &source.to_be_bytes());
            attribute(&mut protocol, 3, &destination.to_be_bytes());
        }
        if let OriginalTransport::Icmp { id, kind, code } = identity.original_transport {
            attribute(&mut protocol, 4, &id.to_be_bytes());
            attribute(&mut protocol, 5, &[kind]);
            attribute(&mut protocol, 6, &[code]);
        }
        let mut tuple = Vec::new();
        attribute(&mut tuple, NESTED | 1, &ip);
        attribute(&mut tuple, NESTED | 2, &protocol);
        let mut bytes = vec![0; HEADER];
        bytes.extend_from_slice(&[2, 0, 0, 0]); // AF_INET, NFNETLINK_V0, res_id.
        attribute(&mut bytes, NESTED | tuple_attribute, &tuple); // One exact tuple, never a filter.
        attribute(&mut bytes, 12, &identity.entry_id_wire); // CTA_ID is mandatory here.
        attribute(&mut bytes, 18, &identity.zone.to_be_bytes());
        let length = bytes.len() as u32; // Fixed typed fields, at most 96 bytes.
        bytes[0..4].copy_from_slice(&length.to_ne_bytes());
        bytes[4..6].copy_from_slice(&CT_DELETE.to_ne_bytes());
        bytes[6..8].copy_from_slice(&REQUEST_ACK.to_ne_bytes());
        bytes[8..12].copy_from_slice(&sequence.get().to_ne_bytes());
        bytes[12..16].copy_from_slice(&port.get().to_ne_bytes());
        Self {
            bytes,
            sequence,
            port,
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Parse one unicast NLMSG_ERROR datagram. Sender port/groups and truncation
    /// must come from the owned socket's recvmsg metadata, not nlmsg_pid.
    /// Extended ACK TLVs and multipart/coalesced messages are deliberately rejected.
    /// Capped errors correlate the retained original header; uncapped errors must
    /// additionally echo every original tuple/zone/ID byte. No retry is performed.
    pub fn parse_ack(
        &self,
        datagram: &[u8],
        sender_port: u32,
        sender_groups: u32,
        truncated: bool,
    ) -> Result<DeleteAck, AckError> {
        if sender_port != 0 || sender_groups != 0 {
            return Err(AckError::NonKernelSender);
        }
        if truncated {
            return Err(AckError::Truncated);
        }
        if !(36..=MAX_REQUEST + 20).contains(&datagram.len())
            || read_u32(datagram, 0) as usize != datagram.len()
            || read_u16(datagram, 4) != 2
        {
            return Err(AckError::InvalidFrame);
        }
        let flags = read_u16(datagram, 6);
        if flags & !CAPPED != 0 {
            return Err(AckError::UnsupportedFlags);
        }
        if read_u32(datagram, 8) != self.sequence.get()
            || read_u32(datagram, 12) != self.port.get()
            || datagram[20..36] != self.bytes[..HEADER]
        {
            return Err(AckError::WrongRequest);
        }
        let error = i32::from_ne_bytes(datagram[16..20].try_into().expect("bounded header"));
        if !(-4095..=0).contains(&error) {
            return Err(AckError::InvalidErrno);
        }
        let header_only = error == 0 || flags & CAPPED != 0;
        if header_only {
            if datagram.len() != 36 {
                return Err(AckError::InvalidFrame);
            }
        } else if datagram.len() != 20 + self.bytes.len() || datagram[36..] != self.bytes[HEADER..]
        {
            return Err(AckError::WrongRequest);
        }
        Ok(match error {
            0 => DeleteAck::Acknowledged,
            -2 => DeleteAck::NoMatchingEntry,
            other => DeleteAck::Rejected {
                errno: (-other) as u16,
            },
        })
    }
}

// Only fixed-size typed fields call this helper; no untrusted attribute allocation.
fn attribute(output: &mut Vec<u8>, kind: u16, payload: &[u8]) {
    let length = 4 + payload.len();
    output.extend_from_slice(&(length as u16).to_ne_bytes());
    output.extend_from_slice(&kind.to_ne_bytes());
    output.extend_from_slice(payload);
    output.resize(output.len() + (4 - length % 4) % 4, 0);
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_ne_bytes(
        bytes[offset..offset + 2]
            .try_into()
            .expect("bounded header"),
    )
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes(
        bytes[offset..offset + 4]
            .try_into()
            .expect("bounded header"),
    )
}

#[cfg(test)]
#[path = "conntrack_wire_tests.rs"]
mod tests;
