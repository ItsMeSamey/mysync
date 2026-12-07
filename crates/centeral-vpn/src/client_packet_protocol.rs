//! Bounded private GUI/helper packet channel. The bootstrap owner authenticates the socket.
#![forbid(unsafe_code)]
use crate::underlay_wire::LeaseBinding;
use centeral_sdk::vpn::{ClientConfiguration, ExitDestinationPolicy};
use serde::{Deserialize, Serialize};
use std::io;
use std::net::Ipv4Addr;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_PACKET: usize = 9000;
pub const MAX_STATUS: usize = 4096;
pub const QUEUE_PACKETS: usize = 32;
const HEADER: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PacketBinding {
    pub binding: LeaseBinding,
    pub allocation_id: [u8; 16],
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Active,
    Suspended,
    NetworkClosed,
    Closed,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    pub owner: PacketBinding,
    pub interface_index: u32,
    pub phase: Phase,
}
#[derive(Debug)]
pub enum Frame {
    Packet(Vec<u8>),
    Status(Status),
    Suspend,
    Start(PacketBinding),
    Offer(PacketBinding),
}
impl Frame {
    fn encode(&self) -> io::Result<Vec<u8>> {
        let (kind, payload) = match self {
            Self::Packet(bytes) if !bytes.is_empty() && bytes.len() <= MAX_PACKET => {
                (0, bytes.clone())
            }
            Self::Packet(_) => return Err(invalid("Invalid local IP frame length")),
            Self::Status(status) => {
                if !status.owner.binding.is_valid() || !valid_interface(status) {
                    return Err(invalid("Invalid packet status binding"));
                }
                let bytes =
                    serde_json::to_vec(status).map_err(|_| invalid("Invalid packet status"))?;
                if bytes.is_empty() || bytes.len() > MAX_STATUS {
                    return Err(invalid("Packet status exceeds limit"));
                }
                (1, bytes)
            }
            Self::Suspend => (2, Vec::new()),
            Self::Start(owner) | Self::Offer(owner) => {
                if !owner.binding.is_valid() {
                    return Err(invalid("Invalid packet handshake binding"));
                }
                let bytes =
                    serde_json::to_vec(owner).map_err(|_| invalid("Invalid packet handshake"))?;
                if bytes.is_empty() || bytes.len() > MAX_STATUS {
                    return Err(invalid("Packet handshake exceeds limit"));
                }
                (if matches!(self, Self::Start(_)) { 3 } else { 4 }, bytes)
            }
        };
        let mut bytes = b"CVIP\x01".to_vec();
        bytes.push(kind);
        bytes.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        bytes.extend(payload);
        Ok(bytes)
    }
}

/// All offsets belong to the connection owner. Dropping read() cannot discard a partial frame.
#[derive(Default)]
pub struct FrameReader {
    header: [u8; HEADER],
    header_read: usize,
    payload: Vec<u8>,
    payload_read: usize,
    failed: bool,
}
impl FrameReader {
    pub async fn read<R: AsyncRead + Unpin>(&mut self, input: &mut R) -> io::Result<Frame> {
        if self.failed {
            return Err(invalid("Packet reader is closed"));
        }
        match self.read_inner(input).await {
            Ok(frame) => {
                *self = Self::default();
                Ok(frame)
            }
            Err(error) => {
                self.failed = true;
                Err(error)
            }
        }
    }
    async fn read_inner<R: AsyncRead + Unpin>(&mut self, input: &mut R) -> io::Result<Frame> {
        while self.header_read < HEADER {
            let count = input.read(&mut self.header[self.header_read..]).await?;
            if count == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.header_read += count;
        }
        if &self.header[..5] != b"CVIP\x01" {
            return Err(invalid("Invalid local packet magic"));
        }
        let length = usize::from(u16::from_be_bytes([self.header[6], self.header[7]]));
        let valid = match self.header[5] {
            0 => (1..=MAX_PACKET).contains(&length),
            1 => (1..=MAX_STATUS).contains(&length),
            2 => length == 0,
            3 | 4 => (1..=MAX_STATUS).contains(&length),
            _ => false,
        };
        if !valid {
            return Err(invalid("Invalid local packet type or length"));
        }
        if self.payload.is_empty() {
            self.payload.resize(length, 0);
        }
        while self.payload_read < length {
            let count = input.read(&mut self.payload[self.payload_read..]).await?;
            if count == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.payload_read += count;
        }
        match self.header[5] {
            0 => Ok(Frame::Packet(std::mem::take(&mut self.payload))),
            1 => {
                let status: Status = serde_json::from_slice(&self.payload)
                    .map_err(|_| invalid("Invalid packet status"))?;
                if !status.owner.binding.is_valid() || !valid_interface(&status) {
                    return Err(invalid("Invalid packet status owner"));
                }
                Ok(Frame::Status(status))
            }
            2 => Ok(Frame::Suspend),
            3 | 4 => {
                let owner: PacketBinding = serde_json::from_slice(&self.payload)
                    .map_err(|_| invalid("Invalid packet handshake"))?;
                if !owner.binding.is_valid() {
                    return Err(invalid("Invalid packet handshake owner"));
                }
                if self.header[5] == 3 {
                    Ok(Frame::Start(owner))
                } else {
                    Ok(Frame::Offer(owner))
                }
            }
            _ => Err(invalid("Invalid local packet type")),
        }
    }
}

fn valid_interface(status: &Status) -> bool {
    status.interface_index != 0 || matches!(status.phase, Phase::NetworkClosed | Phase::Closed)
}

/// One pending frame, with no unbounded buffering. Never replace a partially delivered frame.
#[derive(Default)]
pub struct FrameWriter {
    bytes: Vec<u8>,
    offset: usize,
    failed: bool,
}
impl FrameWriter {
    pub fn idle(&self) -> bool {
        self.bytes.is_empty() && !self.failed
    }
    pub fn enqueue(&mut self, frame: Frame) -> io::Result<()> {
        if !self.idle() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Original frame is pending",
            ));
        }
        self.bytes = frame.encode()?;
        self.offset = 0;
        Ok(())
    }
    pub async fn flush<W: AsyncWrite + Unpin>(&mut self, output: &mut W) -> io::Result<()> {
        if self.failed {
            return Err(invalid("Packet writer is closed"));
        }
        while self.offset < self.bytes.len() {
            match output.write(&self.bytes[self.offset..]).await {
                Ok(0) => {
                    self.failed = true;
                    return Err(io::ErrorKind::WriteZero.into());
                }
                Ok(count) => self.offset += count,
                Err(error) => {
                    self.failed = true;
                    return Err(error);
                }
            }
        }
        self.bytes.clear();
        self.offset = 0;
        Ok(())
    }
}

#[derive(Clone)]
pub struct PacketPolicy {
    configuration: ClientConfiguration,
}
impl PacketPolicy {
    pub fn new(configuration: ClientConfiguration) -> io::Result<Self> {
        configuration
            .validate()
            .map_err(|_| invalid("Invalid packet configuration"))?;
        Ok(Self { configuration })
    }
    pub fn mtu(&self) -> usize {
        usize::from(self.configuration.network.mtu)
    }
    /// outgoing means the local client TUN produced the packet, regardless of which side checks it.
    pub fn validate(&self, packet: &[u8], outgoing: bool) -> io::Result<()> {
        if packet.first().is_some_and(|byte| byte >> 4 == 6) {
            return self
                .configuration
                .network
                .validate_packet_policy(
                    packet,
                    if outgoing {
                        centeral_sdk::vpn::PacketDirection::FromClient
                    } else {
                        centeral_sdk::vpn::PacketDirection::ToClient
                    },
                    self.configuration.access,
                )
                .map_err(|_| invalid("IPv6 client packet is outside its bound policy"));
        }
        if packet.len() < 20 || packet.len() > self.mtu() || packet[0] >> 4 != 4 {
            return Err(invalid("Invalid client IP version or length"));
        }
        let header = usize::from(packet[0] & 15) * 4;
        if header < 20
            || header > packet.len()
            || usize::from(u16::from_be_bytes([packet[2], packet[3]])) != packet.len()
        {
            return Err(invalid("Invalid client IP header"));
        }
        let mut offset = 20;
        while offset < header {
            match packet[offset] {
                0 => break,
                1 => offset += 1,
                kind => {
                    if offset + 1 >= header {
                        return Err(invalid("Truncated IP option"));
                    }
                    let length = usize::from(packet[offset + 1]);
                    if length < 2 || offset + length > header || matches!(kind, 131 | 137) {
                        return Err(invalid("Invalid or source-routing IP option"));
                    }
                    offset += length;
                }
            }
        }
        let source = Ipv4Addr::new(packet[12], packet[13], packet[14], packet[15]);
        let destination = Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]);
        if (outgoing && source != self.configuration.network.ipv4)
            || (!outgoing && destination != self.configuration.network.ipv4)
            || (outgoing && !allowed(destination, self.configuration.access))
            || (!outgoing && !allowed(source, self.configuration.access))
        {
            return Err(invalid("Client packet address is outside its bound policy"));
        }
        Ok(())
    }
}
fn allowed(ip: Ipv4Addr, access: ExitDestinationPolicy) -> bool {
    let [a, b, c, d] = ip.octets();
    if a == 0 || a >= 224 || ip.is_loopback() || ip.is_link_local() || ip.is_broadcast() {
        return false;
    }
    if access == ExitDestinationPolicy::InternetAndPrivateNetworks {
        return true;
    }
    if a == 192 && b == 0 && c == 0 {
        return matches!(d, 9 | 10);
    }
    !ip.is_private()
        && !ip.is_documentation()
        && !(a == 100 && (64..=127).contains(&b))
        && !(a == 198 && (18..=19).contains(&b))
}
pub fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
#[path = "client_packet_tests.rs"]
mod tests;
