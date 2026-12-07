//! Exact retained-flow observation/retirement. Only the original firewall owner
//! constructs this after original TUN destruction; no tuple-only authority API.
use super::*;
use crate::subnet_helper::conntrack_wire::{
    DeleteAck, ExactDeleteRequest, ExactReplyObservationRequest, OriginalTransport,
    ReplyDeleteIdentity,
};
use rustix::net::{
    self, AddressFamily, RecvAncillaryBuffer, RecvFlags, ReturnFlags, SendFlags, SocketFlags,
    SocketType, netlink::SocketAddrNetlink,
};
use std::{io::IoSliceMut, num::NonZeroU32, os::fd::OwnedFd};
use tokio::io::unix::AsyncFd;

pub(super) const MAX_FLOWS: usize = crate::subnet_helper::protocol::ROUTER_FLOW_CAPACITY as usize;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Tuple {
    pub source: Ipv4Addr,
    pub destination: Ipv4Addr,
    pub transport: OriginalTransport,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CapturedFlow {
    pub original: Tuple,
    pub reply: Tuple,
    /// Opaque kernel identity bytes shared by the nft set key and CTA_ID.
    pub id: [u8; 4],
}
impl CapturedFlow {
    fn identity(self) -> ReplyDeleteIdentity {
        ReplyDeleteIdentity {
            source: self.reply.source,
            destination: self.reply.destination,
            transport: self.reply.transport,
            zone: 0,
            entry_id_wire: self.id,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Observe,
    Delete,
    ConfirmAbsent,
}
enum Request {
    Observe(ExactReplyObservationRequest),
    Delete(ExactDeleteRequest),
}
impl Request {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Observe(r) => r.bytes(),
            Self::Delete(r) => r.bytes(),
        }
    }
}
struct Pending {
    request: Request,
    sent: bool,
}
pub(super) struct Retirement {
    socket: AsyncFd<OwnedFd>,
    port: NonZeroU32,
    sequence: u32,
    flows: Vec<CapturedFlow>,
    index: usize,
    stage: Stage,
    pending: Option<Pending>,
    poisoned: bool,
}
impl Retirement {
    pub(super) fn new(flows: Vec<CapturedFlow>) -> Result<Self, String> {
        if flows.len() > MAX_FLOWS {
            return Err("Owned router flow inventory exceeds bound".into());
        }
        let socket = net::socket_with(
            AddressFamily::NETLINK,
            SocketType::RAW,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            Some(net::netlink::NETFILTER),
        )
        .map_err(|e| e.to_string())?;
        net::bind(&socket, &SocketAddrNetlink::new(0, 0)).map_err(|e| e.to_string())?;
        let address =
            SocketAddrNetlink::try_from(net::getsockname(&socket).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        if address.groups() != 0 {
            return Err("Original conntrack socket unexpectedly subscribed".into());
        }
        let port = NonZeroU32::new(address.pid()).ok_or("Original conntrack port absent")?;
        // Tokio 1.53.3 register is unsafe; retain the safe compatibility constructor
        // only for this owned descriptor. The private field is never replaced or
        // exposed mutably, and borrowed I/O cannot close or change its descriptor.
        #[expect(
            deprecated,
            reason = "private stable OwnedFd; safe Tokio compatibility constructor"
        )]
        let socket = AsyncFd::new(socket).map_err(|e| e.to_string())?;
        Ok(Self {
            socket,
            port,
            sequence: 0,
            flows,
            index: 0,
            stage: Stage::Observe,
            pending: None,
            poisoned: false,
        })
    }
    pub(super) async fn finish(&mut self) -> Result<(), String> {
        if self.poisoned {
            return Err("Original conntrack observation is unresolved; owner retained".into());
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while let Some(flow) = self.flows.get(self.index).copied() {
            if self.pending.is_none() {
                self.sequence = self
                    .sequence
                    .checked_add(1)
                    .ok_or("Original conntrack sequence exhausted")?;
                let sequence =
                    NonZeroU32::new(self.sequence).ok_or("Original conntrack sequence absent")?;
                let request = match self.stage {
                    Stage::Delete => Request::Delete(ExactDeleteRequest::encode_reply(
                        flow.identity(),
                        sequence,
                        self.port,
                    )),
                    _ => Request::Observe(ExactReplyObservationRequest::encode(
                        flow.identity(),
                        sequence,
                        self.port,
                    )),
                };
                self.pending = Some(Pending {
                    request,
                    sent: false,
                });
            }
            let response = match tokio::time::timeout_at(deadline, self.exchange()).await {
                Ok(Ok(response)) => response,
                Ok(Err(error)) => {
                    self.poisoned = true;
                    return Err(error);
                }
                Err(_) => {
                    return Err(
                        "Original conntrack operation still pending; socket/request retained"
                            .into(),
                    );
                }
            };
            let request = &self
                .pending
                .as_ref()
                .ok_or("Original CT request missing")?
                .request;
            let present = match request {
                Request::Observe(request) => observation(request, &response, flow),
                Request::Delete(request) => match request.parse_ack(&response, 0, 0, false) {
                    Ok(DeleteAck::Acknowledged | DeleteAck::NoMatchingEntry) => Ok(false),
                    other => Err(format!("Original exact CT deletion unresolved: {other:?}")),
                },
            };
            let present = match present {
                Ok(v) => v,
                Err(e) => {
                    self.poisoned = true;
                    return Err(e);
                }
            };
            self.pending.take();
            match next_stage(self.stage, present)? {
                Some(stage) => self.stage = stage,
                None => {
                    self.index += 1;
                    self.stage = Stage::Observe;
                }
            }
        }
        Ok(())
    }
    async fn exchange(&mut self) -> Result<Vec<u8>, String> {
        while !self
            .pending
            .as_ref()
            .ok_or("Original CT request missing")?
            .sent
        {
            let bytes = self
                .pending
                .as_ref()
                .ok_or("Original CT request missing")?
                .request
                .bytes();
            match net::sendto(
                self.socket.get_ref(),
                bytes,
                SendFlags::DONTWAIT,
                &SocketAddrNetlink::new(0, 0),
            ) {
                Ok(count) if count == bytes.len() => {
                    self.pending
                        .as_mut()
                        .ok_or("Original CT request missing")?
                        .sent = true
                }
                Ok(_) => return Err("Partial original conntrack datagram".into()),
                Err(rustix::io::Errno::AGAIN) => {
                    let mut ready = self.socket.writable().await.map_err(|e| e.to_string())?;
                    ready.clear_ready();
                }
                Err(error) => {
                    return Err(format!(
                        "Original conntrack send outcome unresolved: {error}"
                    ));
                }
            }
        }
        loop {
            let mut bytes = vec![0; 8192];
            let mut control = [];
            let mut ancillary = RecvAncillaryBuffer::new(&mut control);
            match net::recvmsg(
                self.socket.get_ref(),
                &mut [IoSliceMut::new(&mut bytes)],
                &mut ancillary,
                RecvFlags::DONTWAIT,
            ) {
                Ok(message) => {
                    let sender = SocketAddrNetlink::try_from(
                        message.address.ok_or("Original CT sender absent")?,
                    )
                    .map_err(|e| e.to_string())?;
                    if sender.pid() != 0
                        || sender.groups() != 0
                        || message.bytes > bytes.len()
                        || message
                            .flags
                            .intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC)
                    {
                        return Err(
                            "Original CT reply is truncated or not unicast from kernel".into()
                        );
                    }
                    bytes.truncate(message.bytes);
                    return Ok(bytes);
                }
                Err(rustix::io::Errno::AGAIN) => {
                    let mut ready = self.socket.readable().await.map_err(|e| e.to_string())?;
                    ready.clear_ready();
                }
                Err(error) => return Err(format!("Original conntrack receive failed: {error}")),
            }
        }
    }
}

fn next_stage(stage: Stage, present: bool) -> Result<Option<Stage>, String> {
    match stage {
        Stage::Observe if present => Ok(Some(Stage::Delete)),
        Stage::Delete => Ok(Some(Stage::ConfirmAbsent)),
        Stage::ConfirmAbsent if present => {
            Err("Original CT entry remains after acknowledged deletion".into())
        }
        _ => Ok(None),
    }
}

fn u16n(bytes: &[u8]) -> u16 {
    u16::from_ne_bytes(bytes.try_into().expect("checked two bytes"))
}
fn u32n(bytes: &[u8]) -> u32 {
    u32::from_ne_bytes(bytes.try_into().expect("checked four bytes"))
}
fn attrs(bytes: &[u8]) -> Result<BTreeMap<u16, &[u8]>, String> {
    let mut out = BTreeMap::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes.len() - at < 4 {
            return Err("Truncated CT attribute header".into());
        }
        let len = usize::from(u16n(&bytes[at..at + 2]));
        let kind = u16n(&bytes[at + 2..at + 4]) & 0x3fff;
        let padded = (len + 3) & !3;
        if len < 4
            || padded > bytes.len() - at
            || out.insert(kind, &bytes[at + 4..at + len]).is_some()
            || bytes[at + len..at + padded].iter().any(|b| *b != 0)
        {
            return Err("Invalid or repeated CT attribute".into());
        }
        at += padded;
    }
    Ok(out)
}
fn field<'a>(
    fields: &BTreeMap<u16, &'a [u8]>,
    key: u16,
    length: usize,
) -> Result<&'a [u8], String> {
    fields
        .get(&key)
        .copied()
        .filter(|v| v.len() == length)
        .ok_or_else(|| "Required exact CT field absent".into())
}
fn tuple(bytes: &[u8]) -> Result<Tuple, String> {
    let tuple = attrs(bytes)?;
    if tuple.len() != 2 {
        return Err("Directional-zone or unknown CT tuple attributes unsupported".into());
    }
    let ip = attrs(tuple.get(&1).ok_or("CT IP tuple absent")?)?;
    if ip.len() != 2 {
        return Err("Unexpected CT IP tuple".into());
    }
    let source = Ipv4Addr::from(<[u8; 4]>::try_from(field(&ip, 1, 4)?).expect("checked IPv4"));
    let destination = Ipv4Addr::from(<[u8; 4]>::try_from(field(&ip, 2, 4)?).expect("checked IPv4"));
    let p = attrs(tuple.get(&2).ok_or("CT protocol tuple absent")?)?;
    let transport = match field(&p, 1, 1)?[0] {
        protocol @ (6 | 17) if p.len() == 3 => {
            let source = u16::from_be_bytes(field(&p, 2, 2)?.try_into().expect("checked port"));
            let destination =
                u16::from_be_bytes(field(&p, 3, 2)?.try_into().expect("checked port"));
            if protocol == 6 {
                OriginalTransport::Tcp {
                    source,
                    destination,
                }
            } else {
                OriginalTransport::Udp {
                    source,
                    destination,
                }
            }
        }
        1 if p.len() == 4 => OriginalTransport::Icmp {
            id: u16::from_be_bytes(field(&p, 4, 2)?.try_into().expect("checked ICMP id")),
            kind: field(&p, 5, 1)?[0],
            code: field(&p, 6, 1)?[0],
        },
        _ => return Err("Unsupported observed CT transport".into()),
    };
    Ok(Tuple {
        source,
        destination,
        transport,
    })
}
fn observation(
    request: &ExactReplyObservationRequest,
    bytes: &[u8],
    expected: CapturedFlow,
) -> Result<bool, String> {
    if bytes.len() < 20 {
        return Err("Truncated original CT observation".into());
    }
    if u16n(&bytes[4..6]) == 2 {
        return match request.parse_error(bytes, 0, 0, false) {
            Ok(DeleteAck::NoMatchingEntry) => Ok(false),
            other => Err(format!("Original exact CT observation failed: {other:?}")),
        };
    }
    // ctnetlink_fill_info sets MULTI whenever a nonzero recipient port is used,
    // including this single exact GET; get_conntrack sends no NLMSG_DONE.
    if u32n(&bytes[..4]) as usize != bytes.len()
        || u16n(&bytes[4..6]) != 0x100
        || u16n(&bytes[6..8]) != 2
        || u32n(&bytes[8..12]) != request.sequence()
        || u32n(&bytes[12..16]) != request.port()
        || bytes[16..20] != [2, 0, 0, 0]
    {
        return Err("Original CT observation envelope differs".into());
    }
    let fields = attrs(&bytes[20..])?;
    if fields.get(&18).is_some_and(|v| *v != [0, 0]) {
        return Err("Observed CT zone differs".into());
    }
    let actual = CapturedFlow {
        original: tuple(fields.get(&1).ok_or("Original CT tuple absent")?)?,
        reply: tuple(fields.get(&2).ok_or("Reply CT tuple absent")?)?,
        id: field(&fields, 12, 4)?
            .try_into()
            .expect("checked opaque CT id"),
    };
    // The retained original TUN is already destroyed. A different object found at
    // the recorded reply key is not adopted or deleted, even if its IPs match.
    if actual.reply != expected.reply {
        return Err("Conntrack reply tuple differs from the exact lookup key".into());
    }
    Ok(actual == expected)
}

#[cfg(test)]
#[path = "subnet_router_retirement_tests.rs"]
mod tests;
