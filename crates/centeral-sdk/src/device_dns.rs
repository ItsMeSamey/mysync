//! Bounded, in-process IPv4 DNS endpoint for an original TUN owner.
//!
//! This module does not grant network or name authority. Before resolving a query,
//! accepting an answer, or writing a packet, the caller must revalidate its original
//! account, runtime, packet lease and underlay. Reserved names must never be sent to
//! an upstream resolver. `stop` discards local work; the caller owns its write fence.
//! All times are milliseconds from one monotonic origin, not wall-clock timestamps.

#[path = "subnet_tcp.rs"]
pub mod subnet_tcp;

use smoltcp::{
    iface::{Config, Interface, Route, SocketHandle, SocketSet},
    phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken},
    socket::{tcp, udp},
    time::{Duration, Instant},
    wire::{HardwareAddress, IpCidr, IpEndpoint},
};
use std::{
    collections::{BTreeMap, VecDeque},
    net::Ipv4Addr,
};

const LIMIT: usize = 16;
const PACKETS: usize = 32;
const MAX_DNS: usize = 4096;
const MAX_SYSTEM_ANSWER: usize = 8192;
const DEADLINE_MS: u64 = 2000;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("DNS endpoint address is unavailable")]
    InvalidAddress,
    #[error("DNS endpoint MTU is invalid")]
    InvalidMtu,
    #[error("DNS endpoint time is invalid")]
    InvalidTime,
    #[error("DNS endpoint is stopped")]
    Stopped,
    #[error("DNS answer does not match the pending question")]
    InvalidAnswer,
    #[error("DNS endpoint token space is exhausted")]
    Exhausted,
    #[error("DNS packet stack could not complete the operation")]
    Stack,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ingress {
    NotDns,
    Consumed,
    Backpressure,
}

/// Intentionally not Debug: names and answer bytes are private application data.
pub struct Query {
    pub token: u64,
    pub bytes: Vec<u8>,
}

struct MemoryDevice {
    rx: VecDeque<Vec<u8>>,
    tx: VecDeque<Vec<u8>>,
    mtu: usize,
}
struct Receive(Vec<u8>);
struct Transmit<'a>(&'a mut VecDeque<Vec<u8>>);
impl RxToken for Receive {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}
impl TxToken for Transmit<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut packet = vec![0; len];
        let result = f(&mut packet);
        self.0.push_back(packet);
        result
    }
}
impl Device for MemoryDevice {
    type RxToken<'a>
        = Receive
    where
        Self: 'a;
    type TxToken<'a>
        = Transmit<'a>
    where
        Self: 'a;
    fn receive(&mut self, _: Instant) -> Option<(Receive, Transmit<'_>)> {
        if self.tx.len() >= PACKETS {
            return None;
        }
        self.rx
            .pop_front()
            .map(|packet| (Receive(packet), Transmit(&mut self.tx)))
    }
    fn transmit(&mut self, _: Instant) -> Option<Transmit<'_>> {
        (self.tx.len() < PACKETS).then_some(Transmit(&mut self.tx))
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = self.mtu;
        caps.max_burst_size = Some(1);
        caps
    }
}

#[derive(Clone)]
struct Question {
    id: u16,
    flags: u16,
    canonical: Vec<u8>,
    udp_limit: usize,
}
impl Question {
    fn parse(bytes: &[u8], response: bool) -> Option<Self> {
        Self::parse_with_limit(bytes, response, MAX_DNS)
    }
    fn parse_with_limit(bytes: &[u8], response: bool, limit: usize) -> Option<Self> {
        if !(12..=limit).contains(&bytes.len()) {
            return None;
        }
        let flags = word(bytes, 2)?;
        if (flags & 0x8000 != 0) != response || flags & 0x7800 != 0 || word(bytes, 4)? != 1 {
            return None;
        }
        let (name, end) = name(bytes, 12)?;
        let end = end.checked_add(4)?;
        let tail = bytes.get(end - 4..end)?;
        if tail[2..] != [0, 1] {
            return None;
        }
        let mut canonical = name;
        canonical.extend_from_slice(tail);
        let mut udp_limit = 512;
        if !response {
            if word(bytes, 6)? != 0 || word(bytes, 8)? != 0 || flags & 0x020f != 0 {
                return None;
            }
            match word(bytes, 10)? {
                0 if end == bytes.len() => (),
                1 => {
                    // The only query additional record accepted is EDNS(0) OPT.
                    if bytes.get(end) != Some(&0)
                        || word(bytes, end + 1)? != 41
                        || *bytes.get(end + 6)? != 0
                        || *bytes.get(end + 5)? != 0
                    {
                        return None;
                    }
                    let size = word(bytes, end + 3)? as usize;
                    let options = word(bytes, end + 9)? as usize;
                    if end + 11 + options != bytes.len() {
                        return None;
                    }
                    let mut cursor = end + 11;
                    while cursor < bytes.len() {
                        let length = word(bytes, cursor + 2)? as usize;
                        cursor = cursor.checked_add(4 + length)?;
                        if cursor > bytes.len() {
                            return None;
                        }
                    }
                    udp_limit = size.clamp(512, MAX_DNS);
                }
                _ => return None,
            }
        }
        Some(Self {
            id: word(bytes, 0)?,
            flags,
            canonical,
            udp_limit,
        })
    }
    fn query(bytes: &[u8], system_proxy: bool) -> Option<Self> {
        let question = Self::parse(bytes, false)?;
        if system_proxy {
            let name_len = question.canonical.len() - 4;
            let labels = &question.canonical[..name_len];
            let typ = word(&question.canonical, name_len)?;
            if typ == 0 || word(bytes, 2)? & 0x0040 != 0 {
                return None;
            }
            let mut cursor = 0;
            while cursor < labels.len() && labels[cursor] != 0 {
                if labels[cursor..].eq_ignore_ascii_case(b"\x08centeral\x08internal\x00") {
                    return None;
                }
                cursor += usize::from(labels[cursor]) + 1;
            }
        }
        Some(question)
    }

    fn matches(&self, bytes: &[u8], limit: usize) -> bool {
        Self::parse_with_limit(bytes, true, limit).is_some_and(|other| {
            let ours = self.canonical.len() - 4;
            let theirs = other.canonical.len() - 4;
            self.id == other.id
                && self.canonical[..ours].eq_ignore_ascii_case(&other.canonical[..theirs])
                && self.canonical[ours..] == other.canonical[theirs..]
        })
    }
    fn response(&self, rcode: u16, truncated: bool) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(12 + self.canonical.len());
        bytes.extend_from_slice(&self.id.to_be_bytes());
        let flags =
            0x8000 | (self.flags & 0x0110) | (rcode & 15) | if truncated { 0x0200 } else { 0 };
        bytes.extend_from_slice(&flags.to_be_bytes());
        bytes.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
        bytes.extend_from_slice(&self.canonical);
        bytes
    }
}
fn word(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        bytes.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}
fn name(bytes: &[u8], start: usize) -> Option<(Vec<u8>, usize)> {
    let mut cursor = start;
    let mut end = None;
    let mut out = Vec::new();
    for _ in 0..128 {
        let length = *bytes.get(cursor)? as usize;
        if length & 0xc0 == 0xc0 {
            let target = ((length & 63) << 8) | *bytes.get(cursor + 1)? as usize;
            if target < 12 || target >= cursor {
                return None;
            }
            end.get_or_insert(cursor + 2);
            cursor = target;
        } else if length <= 63 {
            out.push(length as u8);
            cursor += 1;
            if length == 0 {
                return Some((out, end.unwrap_or(cursor)));
            }
            out.extend_from_slice(bytes.get(cursor..cursor.checked_add(length)?)?);
            if out.len() >= 255 {
                return None;
            }
            cursor += length;
        } else {
            return None;
        }
    }
    None
}

// The question and transaction are matched separately. Check the DNS wire
// envelope without interpreting opaque RDATA for unknown record types.
fn complete_response(bytes: &[u8]) -> bool {
    fn records(bytes: &[u8], cursor: &mut usize, count: u16) -> Option<()> {
        // Every resource record needs at least a root name and its fixed header.
        if usize::from(count) > bytes.len().checked_sub(*cursor)? / 11 {
            return None;
        }
        for _ in 0..count {
            let (_, name_end) = name(bytes, *cursor)?;
            let length = usize::from(word(bytes, name_end.checked_add(8)?)?);
            *cursor = name_end.checked_add(10)?.checked_add(length)?;
            if *cursor > bytes.len() {
                return None;
            }
        }
        Some(())
    }
    (|| {
        let (_, question_end) = name(bytes, 12)?;
        let mut cursor = question_end.checked_add(4)?;
        for offset in [6, 8, 10] {
            records(bytes, &mut cursor, word(bytes, offset)?)?;
        }
        Some(cursor == bytes.len())
    })() == Some(true)
}

enum Destination {
    Udp(IpEndpoint),
    Tcp(usize),
}
struct Pending {
    destination: Destination,
    question: Question,
    bytes: Vec<u8>,
    delivered: bool,
    deadline: u64,
    answer: Option<Vec<u8>>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TcpPhase {
    PreQuery { deadline: u64 },
    Query { deadline: u64 },
    Responding { deadline: u64 },
}
impl TcpPhase {
    fn deadline(self) -> u64 {
        match self {
            Self::PreQuery { deadline }
            | Self::Query { deadline }
            | Self::Responding { deadline } => deadline,
        }
    }
}
struct TcpSlot {
    handle: SocketHandle,
    phase: Option<TcpPhase>,
    input: Vec<u8>,
    token: Option<u64>,
    response: Option<Vec<u8>>,
    written: usize,
    closing: bool,
}
impl TcpSlot {
    fn reset(&mut self) {
        self.phase = None;
        self.input.clear();
        self.token = None;
        self.response = None;
        self.written = 0;
        self.closing = false;
    }
}

/// A single generation's packet endpoint. Not a resolver and never an OS socket.
pub struct EndpointDns {
    local: Ipv4Addr,
    dns: Ipv4Addr,
    now: u64,
    next_token: u64,
    system_proxy: bool,
    stopped: bool,
    device: MemoryDevice,
    interface: Interface,
    sockets: SocketSet<'static>,
    udp: SocketHandle,
    tcp: Vec<TcpSlot>,
    pending: BTreeMap<u64, Pending>,
}
impl EndpointDns {
    pub fn new(
        local: Ipv4Addr,
        dns: Ipv4Addr,
        occupied: &[Ipv4Addr],
        mtu: u16,
        random_seed: u64,
        now_ms: u64,
    ) -> Result<Self, Error> {
        Self::with_mode(local, dns, occupied, mtu, random_seed, now_ms, false)
    }

    fn with_mode(
        local: Ipv4Addr,
        dns: Ipv4Addr,
        occupied: &[Ipv4Addr],
        mtu: u16,
        random_seed: u64,
        now_ms: u64,
        system_proxy: bool,
    ) -> Result<Self, Error> {
        let unicast = |a: Ipv4Addr| {
            !a.is_unspecified()
                && !a.is_broadcast()
                && !a.is_multicast()
                && !a.is_loopback()
                && a.octets()[0] != 0
                && a.octets()[0] < 224
        };
        if !unicast(local) || !unicast(dns) || local == dns || occupied.contains(&dns) {
            return Err(Error::InvalidAddress);
        }
        if !(576..=8192).contains(&mtu) {
            return Err(Error::InvalidMtu);
        }
        let now = instant(now_ms)?;
        let mut device = MemoryDevice {
            rx: VecDeque::new(),
            tx: VecDeque::new(),
            mtu: mtu as usize,
        };
        let mut config = Config::new(HardwareAddress::Ip);
        config.random_seed = random_seed;
        let mut interface = Interface::new(config, &mut device, now);
        let mut address_added = false;
        interface.update_ip_addrs(|addrs| {
            address_added = addrs.push(IpCidr::new(dns.into(), 32)).is_ok();
        });
        if !address_added {
            return Err(Error::Stack);
        }
        // This is solely an in-memory host route, not a host OS route or gateway.
        let mut route_added = false;
        interface.routes_mut().update(|routes| {
            route_added = routes
                .push(Route {
                    cidr: IpCidr::new(local.into(), 32),
                    via_router: local.into(),
                    preferred_until: None,
                    expires_at: None,
                })
                .is_ok();
        });
        if !route_added {
            return Err(Error::Stack);
        }
        interface.set_reassembly_timeout(Duration::from_millis(DEADLINE_MS));
        let mut sockets = SocketSet::new(Vec::new());
        let buffer = || {
            udp::PacketBuffer::new(
                vec![udp::PacketMetadata::EMPTY; LIMIT],
                vec![0; MAX_DNS * LIMIT],
            )
        };
        let mut udp = udp::Socket::new(buffer(), buffer());
        udp.bind((dns, 53)).map_err(|_| Error::Stack)?;
        let udp = sockets.add(udp);
        let tcp_answer_limit = if system_proxy {
            MAX_SYSTEM_ANSWER
        } else {
            MAX_DNS
        };
        let mut tcp = Vec::with_capacity(LIMIT);
        for _ in 0..LIMIT {
            let mut socket = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; MAX_DNS + 2]),
                tcp::SocketBuffer::new(vec![0; tcp_answer_limit + 2]),
            );
            socket.set_timeout(Some(Duration::from_millis(DEADLINE_MS)));
            socket.set_ack_delay(None);
            socket.set_nagle_enabled(false);
            socket.listen((dns, 53)).map_err(|_| Error::Stack)?;
            tcp.push(TcpSlot {
                handle: sockets.add(socket),
                phase: None,
                input: Vec::new(),
                token: None,
                response: None,
                written: 0,
                closing: false,
            });
        }
        Ok(Self {
            local,
            dns,
            now: now_ms,
            next_token: 1,
            system_proxy,
            stopped: false,
            device,
            interface,
            sockets,
            udp,
            tcp,
            pending: BTreeMap::new(),
        })
    }
    /// The negotiated system proxy reuses this endpoint with persistent TCP framing
    /// and validates the complete DNS response envelope before publication.
    pub fn new_system_proxy(
        local: Ipv4Addr,
        dns: Ipv4Addr,
        occupied: &[Ipv4Addr],
        mtu: u16,
        random_seed: u64,
        now_ms: u64,
    ) -> Result<Self, Error> {
        Self::with_mode(local, dns, occupied, mtu, random_seed, now_ms, true)
    }

    /// A dispatched question can disappear at its original deadline or when its
    /// TCP flow closes; callers cancel that exact upstream token in either case.
    pub fn query_pending(&mut self, token: u64, now_ms: u64) -> Result<bool, Error> {
        self.drive(now_ms)?;
        Ok(self
            .pending
            .get(&token)
            .is_some_and(|p| p.delivered && p.answer.is_none()))
    }

    fn clock(&mut self, now_ms: u64) -> Result<Instant, Error> {
        if self.stopped {
            return Err(Error::Stopped);
        }
        if now_ms < self.now {
            return Err(Error::InvalidTime);
        }
        let now = instant(now_ms)?;
        self.now = now_ms;
        Ok(now)
    }
    /// NotDns is the only result permitting the original caller to forward a packet.
    /// Backpressure means the packet was not accepted; retain and retry it once ready.
    pub fn ingest(&mut self, packet: &[u8], now_ms: u64) -> Result<Ingress, Error> {
        self.clock(now_ms)?;
        if packet.len() < 20 || packet[0] >> 4 != 4 || packet[16..20] != self.dns.octets() {
            return Ok(Ingress::NotDns);
        }
        if packet.len() > self.device.mtu
            || packet[12..16] != self.local.octets()
            || ![6, 17].contains(&packet[9])
        {
            return Ok(Ingress::Consumed);
        }
        let header = (packet[0] as usize & 15) * 4;
        if header < 20 || header > packet.len() || word(packet, 2) != Some(packet.len() as u16) {
            return Ok(Ingress::Consumed);
        }
        // Later fragments lack ports; the stack owns bounded reassembly/checksums.
        if word(packet, 6).is_some_and(|bits| bits & 0x1fff == 0)
            && word(packet, header + 2) != Some(53)
        {
            return Ok(Ingress::Consumed);
        }
        if self.device.rx.len() == PACKETS || self.device.tx.len() == PACKETS {
            return Ok(Ingress::Backpressure);
        }
        self.device.rx.push_back(packet.to_vec());
        self.drive(now_ms)?;
        Ok(Ingress::Consumed)
    }
    pub fn next_query(&mut self, now_ms: u64) -> Result<Option<Query>, Error> {
        // Dispatch itself is a fresh deadline boundary: an upstream callback or
        // cancellation may have delayed the caller since its last packet poll.
        self.drive(now_ms)?;
        Ok(self.pending.iter_mut().find_map(|(&token, pending)| {
            if pending.delivered || pending.answer.is_some() {
                return None;
            }
            pending.delivered = true;
            Some(Query {
                token,
                bytes: pending.bytes.clone(),
            })
        }))
    }
    /// Only a caller-correlated answer from the original current lease may be passed.
    pub fn answer(&mut self, token: u64, bytes: &[u8], now_ms: u64) -> Result<bool, Error> {
        self.clock(now_ms)?;
        self.drive(now_ms)?;
        let Some(pending) = self.pending.get_mut(&token) else {
            return Ok(false);
        };
        if pending.answer.is_some() {
            return Ok(false);
        }
        let limit = if self.system_proxy {
            MAX_SYSTEM_ANSWER
        } else {
            MAX_DNS
        };
        if !pending.delivered
            || !pending.question.matches(bytes, limit)
            || (self.system_proxy && !complete_response(bytes))
        {
            return Err(Error::InvalidAnswer);
        }
        pending.answer = Some(bytes.to_vec());
        self.drive(now_ms)?;
        Ok(true)
    }
    pub fn fail(&mut self, token: u64, now_ms: u64) -> Result<bool, Error> {
        self.clock(now_ms)?;
        self.drive(now_ms)?;
        let Some(pending) = self.pending.get_mut(&token) else {
            return Ok(false);
        };
        if pending.answer.is_some() {
            return Ok(false);
        }
        pending.answer = Some(pending.question.response(2, false));
        self.drive(now_ms)?;
        Ok(true)
    }
    pub fn poll_packet(&mut self, now_ms: u64) -> Result<Option<Vec<u8>>, Error> {
        self.clock(now_ms)?;
        self.drive(now_ms)?;
        Ok(self.device.tx.pop_front())
    }
    pub fn stop(&mut self) {
        self.stopped = true;
        self.pending.clear();
        self.device.rx.clear();
        self.device.tx.clear();
        self.sockets.get_mut::<udp::Socket>(self.udp).close();
        for slot in &mut self.tcp {
            self.sockets.get_mut::<tcp::Socket>(slot.handle).abort();
            slot.reset();
        }
    }
    fn insert(
        &mut self,
        bytes: Vec<u8>,
        question: Question,
        destination: Destination,
    ) -> Result<u64, Error> {
        let token = self.next_token;
        self.next_token = token.checked_add(1).ok_or(Error::Exhausted)?;
        self.pending.insert(
            token,
            Pending {
                destination,
                question,
                bytes,
                delivered: false,
                deadline: self.now.saturating_add(DEADLINE_MS),
                answer: None,
            },
        );
        Ok(token)
    }
    fn drive(&mut self, now_ms: u64) -> Result<(), Error> {
        let now = self.clock(now_ms)?;
        self.interface
            .poll(now, &mut self.device, &mut self.sockets);
        let expired: Vec<_> = self
            .pending
            .iter()
            .filter_map(|(&token, p)| (p.deadline <= now_ms).then_some(token))
            .collect();
        for token in expired {
            if let Some(p) = self.pending.remove(&token)
                && let Destination::Udp(endpoint) = p.destination
            {
                let _ = self
                    .sockets
                    .get_mut::<udp::Socket>(self.udp)
                    .send_slice(&p.question.response(2, false), endpoint);
            }
        }
        // Process active TCP connections before admitting UDP; each active TCP slot
        // reserves one of the sixteen admission positions, even before its question.
        for index in 0..self.tcp.len() {
            let slot = &mut self.tcp[index];
            let socket = self.sockets.get_mut::<tcp::Socket>(slot.handle);
            if socket.state() == tcp::State::Closed {
                if let Some(token) = slot.token {
                    self.pending.remove(&token);
                }
                slot.reset();
                continue;
            }
            if socket.is_listening() {
                // A reset during SYN-RECEIVED can return to LISTEN without first
                // visiting CLOSED; discard that former connection's deadline.
                if let Some(token) = slot.token {
                    self.pending.remove(&token);
                }
                slot.reset();
                continue;
            }
            // Fixed phase deadlines never extend on a trickled byte or ACK.
            // At most two seconds each: initial framing, accepted query, reply
            // and FIN drain. An accepted question gets its full lookup budget.
            let phase = *slot.phase.get_or_insert(TcpPhase::PreQuery {
                deadline: now_ms.saturating_add(DEADLINE_MS),
            });
            if now_ms >= phase.deadline() {
                socket.abort();
                if let Some(token) = slot.token {
                    self.pending.remove(&token);
                }
                slot.reset();
                continue;
            }
            // may_recv() is false before the final handshake ACK, not only at
            // EOF. Keep this slot's fixed deadline and budget while awaiting it.
            if socket.state() == tcp::State::SynReceived {
                continue;
            }
            if slot.token.is_none() && !slot.closing {
                let mut chunk = [0; MAX_DNS + 2];
                while socket.can_recv() {
                    let cap = if self.system_proxy {
                        chunk.len() - slot.input.len()
                    } else {
                        chunk.len()
                    };
                    if cap == 0 {
                        break;
                    }
                    let read = socket
                        .recv_slice(&mut chunk[..cap])
                        .map_err(|_| Error::Stack)?;
                    if slot.input.len() + read > MAX_DNS + 2 {
                        socket.abort();
                        slot.closing = true;
                        break;
                    }
                    slot.input.extend_from_slice(&chunk[..read]);
                }
                if slot.input.len() >= 2 {
                    let length = word(&slot.input, 0).ok_or(Error::Stack)? as usize;
                    if !(12..=MAX_DNS).contains(&length)
                        || (!self.system_proxy && slot.input.len() > length + 2)
                    {
                        socket.abort();
                        slot.closing = true;
                    } else if slot.input.len() >= length + 2 {
                        let bytes = slot.input[2..length + 2].to_vec();
                        if let Some(question) = Question::query(&bytes, self.system_proxy) {
                            let token = self.insert(bytes, question, Destination::Tcp(index))?;
                            self.tcp[index].token = Some(token);
                            self.tcp[index].phase = Some(TcpPhase::Query {
                                deadline: now_ms.saturating_add(DEADLINE_MS),
                            });
                            self.tcp[index].input.drain(..length + 2);
                            continue;
                        } else {
                            socket.abort();
                            slot.closing = true;
                        }
                    }
                }
                if !socket.may_recv() && slot.token.is_none() && !slot.closing {
                    if self.system_proxy && slot.input.is_empty() {
                        socket.close();
                        slot.closing = true;
                    } else if self.system_proxy || slot.input.len() < 2 {
                        socket.abort();
                        slot.closing = true;
                    }
                }
            }
        }
        let active = self
            .tcp
            .iter()
            .filter(|slot| {
                let socket = self.sockets.get::<tcp::Socket>(slot.handle);
                !matches!(socket.state(), tcp::State::Closed | tcp::State::Listen)
                    || socket.remote_endpoint().is_some()
            })
            .count();
        let udp_count = self
            .pending
            .values()
            .filter(|p| matches!(p.destination, Destination::Udp(_)))
            .count();
        let mut available = LIMIT.saturating_sub(active + udp_count);
        while self.sockets.get::<udp::Socket>(self.udp).can_recv() {
            let (bytes, metadata) = {
                let (bytes, metadata) = self
                    .sockets
                    .get_mut::<udp::Socket>(self.udp)
                    .recv()
                    .map_err(|_| Error::Stack)?;
                (bytes.to_vec(), metadata)
            };
            if available == 0 {
                continue;
            }
            if let Some(question) = Question::query(&bytes, self.system_proxy) {
                self.insert(bytes, question, Destination::Udp(metadata.endpoint))?;
                available -= 1;
            }
        }
        let ready: Vec<_> = self
            .pending
            .iter()
            .filter_map(|(&token, p)| p.answer.is_some().then_some(token))
            .collect();
        for token in ready {
            let p = self.pending.get(&token).ok_or(Error::Stack)?;
            let answer = p.answer.as_ref().ok_or(Error::Stack)?;
            match p.destination {
                Destination::Udp(endpoint) => {
                    let limit = p.question.udp_limit.min(self.device.mtu - 28);
                    let truncated;
                    let bytes = if answer.len() > limit {
                        truncated = p.question.response(word(answer, 2).unwrap_or(2) & 15, true);
                        &truncated
                    } else {
                        answer
                    };
                    if self
                        .sockets
                        .get_mut::<udp::Socket>(self.udp)
                        .send_slice(bytes, endpoint)
                        .is_ok()
                    {
                        self.pending.remove(&token);
                    }
                }
                Destination::Tcp(index) => {
                    let mut framed = Vec::with_capacity(answer.len() + 2);
                    framed.extend_from_slice(&(answer.len() as u16).to_be_bytes());
                    framed.extend_from_slice(answer);
                    self.tcp[index].response = Some(framed);
                    self.tcp[index].phase = Some(TcpPhase::Responding {
                        deadline: now_ms.saturating_add(DEADLINE_MS),
                    });
                    self.pending.remove(&token);
                }
            }
        }
        let mut listeners = LIMIT.saturating_sub(
            active
                + self
                    .pending
                    .values()
                    .filter(|p| matches!(p.destination, Destination::Udp(_)))
                    .count(),
        );
        for slot in &mut self.tcp {
            let socket = self.sockets.get_mut::<tcp::Socket>(slot.handle);
            if let Some(response) = &slot.response {
                if socket.can_send() && slot.written < response.len() {
                    slot.written += socket
                        .send_slice(&response[slot.written..])
                        .map_err(|_| Error::Stack)?;
                }
                if slot.written == response.len() && !slot.closing {
                    if self.system_proxy {
                        slot.token = None;
                        slot.response = None;
                        slot.written = 0;
                        slot.phase = Some(TcpPhase::PreQuery {
                            deadline: now_ms.saturating_add(DEADLINE_MS),
                        });
                    } else {
                        socket.close();
                        slot.closing = true;
                    }
                }
            }
            // abort() queues a reset. Do not reopen until the stack has actually
            // emitted it; output backpressure must not erase the old TCP tuple.
            if matches!(socket.state(), tcp::State::Closed | tcp::State::Listen)
                && socket.remote_endpoint().is_none()
            {
                if listeners > 0 {
                    if !socket.is_listening() {
                        socket.listen((self.dns, 53)).map_err(|_| Error::Stack)?;
                    }
                    listeners -= 1;
                } else if socket.is_listening() {
                    socket.abort();
                }
            }
        }
        self.interface
            .poll_egress(now, &mut self.device, &mut self.sockets);
        Ok(())
    }
}
fn instant(milliseconds: u64) -> Result<Instant, Error> {
    Ok(Instant::from_millis(
        i64::try_from(milliseconds).map_err(|_| Error::InvalidTime)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCAL: Ipv4Addr = Ipv4Addr::new(100, 80, 0, 2);
    const DNS: Ipv4Addr = Ipv4Addr::new(100, 80, 0, 3);

    fn query() -> Vec<u8> {
        let mut bytes = vec![0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        bytes.extend_from_slice(b"\x03www\x07example\x03org\x00\x00\x01\x00\x01");
        bytes
    }
    fn success(query: &[u8]) -> Vec<u8> {
        let mut bytes = query.to_vec();
        bytes[2] = 0x81;
        bytes[3] = 0x80;
        bytes[7] = 1;
        bytes.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 1, 0, 4, 192, 0, 2, 9]);
        bytes
    }
    struct Client {
        device: MemoryDevice,
        interface: Interface,
        sockets: SocketSet<'static>,
        udp: SocketHandle,
        tcp: SocketHandle,
    }
    impl Client {
        fn new() -> Self {
            let mut device = MemoryDevice {
                rx: VecDeque::new(),
                tx: VecDeque::new(),
                mtu: 1280,
            };
            let mut config = Config::new(HardwareAddress::Ip);
            config.random_seed = 99;
            let mut interface = Interface::new(config, &mut device, Instant::from_millis(0));
            interface.update_ip_addrs(|a| {
                a.push(IpCidr::new(LOCAL.into(), 24)).unwrap();
            });
            let mut sockets = SocketSet::new(Vec::new());
            let buffer = || {
                udp::PacketBuffer::new(
                    vec![udp::PacketMetadata::EMPTY; LIMIT],
                    vec![0; MAX_DNS * LIMIT],
                )
            };
            let mut udp = udp::Socket::new(buffer(), buffer());
            udp.bind((LOCAL, 40000)).unwrap();
            let udp = sockets.add(udp);
            let tcp = sockets.add(tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; MAX_DNS + 2]),
                tcp::SocketBuffer::new(vec![0; MAX_DNS + 2]),
            ));
            Self {
                device,
                interface,
                sockets,
                udp,
                tcp,
            }
        }
        fn exchange(&mut self, server: &mut EndpointDns, now: u64) {
            // No OS interfaces, sockets or sleeps. Every packet is emitted and
            // validated by one of the two real smoltcp endpoints.
            for _ in 0..8 {
                self.interface
                    .poll(instant(now).unwrap(), &mut self.device, &mut self.sockets);
                while let Some(packet) = self.device.tx.pop_front() {
                    assert_eq!(server.ingest(&packet, now).unwrap(), Ingress::Consumed);
                }
                for _ in 0..PACKETS {
                    let Some(packet) = server.poll_packet(now).unwrap() else {
                        break;
                    };
                    assert_eq!(&packet[12..16], &DNS.octets());
                    assert_eq!(&packet[16..20], &LOCAL.octets());
                    assert!(packet.len() <= 1280);
                    assert!(self.device.rx.len() < PACKETS);
                    self.device.rx.push_back(packet);
                }
            }
        }
        fn send_udp(&mut self, bytes: &[u8]) {
            self.sockets
                .get_mut::<udp::Socket>(self.udp)
                .send_slice(bytes, (DNS, 53))
                .unwrap();
        }
        fn read_udp(&mut self) -> Vec<u8> {
            self.sockets
                .get_mut::<udp::Socket>(self.udp)
                .recv()
                .unwrap()
                .0
                .to_vec()
        }
    }
    fn server() -> EndpointDns {
        EndpointDns::new(LOCAL, DNS, &[LOCAL], 1280, 17, 0).unwrap()
    }

    #[test]
    fn udp_packets_roundtrip_and_stale_answers_cannot_reuse_tokens() {
        let mut server = server();
        let mut client = Client::new();
        let original = query();
        client.send_udp(&original);
        client.exchange(&mut server, 0);
        let first = server.next_query(0).unwrap().unwrap();
        assert_eq!(first.bytes, original);
        assert!(server.next_query(0).unwrap().is_none());
        let answer = success(&original);
        assert!(server.answer(first.token, &answer, 1).unwrap());
        client.exchange(&mut server, 1);
        assert_eq!(client.read_udp(), answer);
        assert!(!server.answer(first.token, &answer, 1).unwrap());
        client.send_udp(&original);
        client.exchange(&mut server, 2);
        let second = server.next_query(2).unwrap().unwrap();
        assert!(second.token > first.token);
        assert!(!server.answer(first.token, &answer, 2).unwrap());
        assert!(server.fail(second.token, 3).unwrap());
        client.exchange(&mut server, 3);
        assert_eq!(word(&client.read_udp(), 2).unwrap() & 15, 2);
    }

    #[test]
    fn oversized_udp_answer_is_a_complete_truncated_dns_message() {
        let mut server = server();
        let mut client = Client::new();
        let original = query();
        client.send_udp(&original);
        client.exchange(&mut server, 0);
        let pending = server.next_query(0).unwrap().unwrap();
        let mut answer = original.clone();
        answer[2] = 0x81;
        answer[7] = 1;
        // A syntactically complete TXT RR exceeding the classic 512-byte limit.
        answer.extend_from_slice(&[0xc0, 12, 0, 16, 0, 1, 0, 0, 0, 0, 2, 2]);
        answer.push(255);
        answer.extend_from_slice(&[b'x'; 255]);
        answer.push(255);
        answer.extend_from_slice(&[b'y'; 255]);
        answer.push(1);
        answer.push(b'z');
        assert!(server.answer(pending.token, &answer, 1).unwrap());
        client.exchange(&mut server, 1);
        let received = client.read_udp();
        assert!(received.len() <= 512);
        assert_ne!(word(&received, 2).unwrap() & 0x0200, 0);
        assert_eq!(word(&received, 6), Some(0));
        assert_eq!(&received[12..], &original[12..]);
    }

    #[test]
    fn tcp_partial_frame_roundtrip_and_fin_are_owned_by_the_stack() {
        let mut server = server();
        let mut client = Client::new();
        client
            .sockets
            .get_mut::<tcp::Socket>(client.tcp)
            .connect(client.interface.context(), (DNS, 53), (LOCAL, 40001))
            .unwrap();
        client.exchange(&mut server, 0);
        assert!(client.sockets.get::<tcp::Socket>(client.tcp).can_send());
        let original = query();
        let prefix = (original.len() as u16).to_be_bytes();
        client
            .sockets
            .get_mut::<tcp::Socket>(client.tcp)
            .send_slice(&prefix[..1])
            .unwrap();
        client.exchange(&mut server, 10);
        assert!(server.next_query(10).unwrap().is_none());
        let mut rest = vec![prefix[1]];
        rest.extend_from_slice(&original);
        client
            .sockets
            .get_mut::<tcp::Socket>(client.tcp)
            .send_slice(&rest)
            .unwrap();
        client.exchange(&mut server, 30);
        let pending = server.next_query(30).unwrap().unwrap();
        assert_eq!(pending.bytes, original);
        let answer = success(&original);
        assert!(server.answer(pending.token, &answer, 40).unwrap());
        client.exchange(&mut server, 40);
        let mut received = vec![0; answer.len() + 2];
        let socket = client.sockets.get_mut::<tcp::Socket>(client.tcp);
        assert_eq!(socket.recv_slice(&mut received).unwrap(), received.len());
        assert_eq!(word(&received, 0), Some(answer.len() as u16));
        assert_eq!(&received[2..], answer);
        assert!(!socket.may_recv(), "server FIN must reach the real client");
        socket.close();
        client.exchange(&mut server, 80);
        assert_eq!(
            client.sockets.get::<tcp::Socket>(client.tcp).state(),
            tcp::State::Closed
        );
        assert!(server.pending.is_empty());
        server.stop();
        assert!(server.tcp.iter().all(
            |slot| server.sockets.get::<tcp::Socket>(slot.handle).state() == tcp::State::Closed
        ));
    }

    #[test]
    fn pending_udp_expires_and_stop_discards_all_packets_and_callbacks() {
        let mut server = server();
        let mut client = Client::new();
        client.send_udp(&query());
        client.exchange(&mut server, 0);
        let pending = server.next_query(0).unwrap().unwrap();
        assert!(
            !server
                .answer(pending.token, &success(&query()), DEADLINE_MS)
                .unwrap()
        );
        client.exchange(&mut server, DEADLINE_MS);
        assert_eq!(word(&client.read_udp(), 2).unwrap() & 15, 2);
        server.stop();
        assert!(matches!(
            server.next_query(DEADLINE_MS),
            Err(Error::Stopped)
        ));
        assert!(server.device.rx.is_empty() && server.device.tx.is_empty());
        assert!(matches!(
            server.poll_packet(DEADLINE_MS),
            Err(Error::Stopped)
        ));
        assert_eq!(
            server.answer(pending.token, &success(&query()), DEADLINE_MS),
            Err(Error::Stopped)
        );
    }

    #[test]
    fn delayed_query_dispatch_rechecks_deadline_before_releasing_private_bytes() {
        let mut server = server();
        let mut client = Client::new();
        client.send_udp(&query());
        client.exchange(&mut server, 0);
        assert_eq!(server.pending.len(), 1);
        assert!(server.pending.values().all(|pending| !pending.delivered));
        // Simulate an upstream cancellation blocking the caller. No packet poll
        // occurs between initial admission and the later query-dispatch request.
        assert!(server.next_query(DEADLINE_MS).unwrap().is_none());
        assert!(server.pending.is_empty());
        client.exchange(&mut server, DEADLINE_MS);
        assert_eq!(word(&client.read_udp(), 2).unwrap() & 15, 2);
    }

    #[test]
    fn address_time_and_question_type_boundaries_are_explicit() {
        assert!(matches!(
            EndpointDns::new(LOCAL, LOCAL, &[], 1280, 0, 0),
            Err(Error::InvalidAddress)
        ));
        assert!(matches!(
            EndpointDns::new(LOCAL, DNS, &[DNS], 1280, 0, 0),
            Err(Error::InvalidAddress)
        ));
        let mut server = server();
        assert!(server.poll_packet(50).unwrap().is_none());
        assert!(matches!(server.poll_packet(49), Err(Error::InvalidTime)));
        let mut original = query();
        let at = original.len() - 4;
        original[at + 1] = 65;
        let question = Question::parse(&original, false).unwrap();
        let mut response = original.clone();
        response[2] |= 0x80;
        response[at + 1] = 97;
        assert!(!question.matches(&response, MAX_DNS));
        response[at + 1] = 65;
        assert!(question.matches(&response, MAX_DNS));
    }

    #[test]
    fn fragmented_edns_query_is_reassembled_by_smoltcp() {
        let mut server = server();
        let mut client = Client::new();
        let mut original = query();
        original[11] = 1;
        original.extend_from_slice(&[0, 0, 41, 16, 0, 0, 0, 0, 0, 6, 68]);
        original.extend_from_slice(&[0, 12, 6, 64]);
        original.extend_from_slice(&[0; 1600]);
        client.send_udp(&original);
        client.exchange(&mut server, 0);
        let pending = server.next_query(0).unwrap().unwrap();
        assert_eq!(pending.bytes, original);
        assert!(server.fail(pending.token, 1).unwrap());
        client.exchange(&mut server, 1);
        assert_eq!(word(&client.read_udp(), 2).unwrap() & 15, 2);
    }

    #[test]
    fn full_admission_is_bounded_and_non_dns_packets_are_not_intercepted() {
        let mut server = server();
        let mut client = Client::new();
        for id in 0..LIMIT + 2 {
            let mut bytes = query();
            bytes[..2].copy_from_slice(&(id as u16).to_be_bytes());
            client.send_udp(&bytes);
            client.exchange(&mut server, id as u64);
        }
        assert_eq!(server.pending.len(), LIMIT);
        assert!(server.tcp.iter().all(|slot| {
            !server
                .sockets
                .get::<tcp::Socket>(slot.handle)
                .is_listening()
        }));
        assert!(server.device.tx.len() <= PACKETS && server.device.rx.len() <= PACKETS);
        let mut other = vec![0; 20];
        other[0] = 0x45;
        other[16..20].copy_from_slice(&Ipv4Addr::new(100, 80, 0, 4).octets());
        assert_eq!(server.ingest(&other, 20).unwrap(), Ingress::NotDns);
        other[16..20].copy_from_slice(&DNS.octets());
        assert_eq!(server.ingest(&other, 20).unwrap(), Ingress::Consumed);
    }

    fn connect_client(client: &mut Client, server: &mut EndpointDns) {
        client
            .sockets
            .get_mut::<tcp::Socket>(client.tcp)
            .connect(client.interface.context(), (DNS, 53), (LOCAL, 40001))
            .unwrap();
        client.exchange(server, 0);
        assert!(client.sockets.get::<tcp::Socket>(client.tcp).can_send());
    }

    fn send_tcp_query(client: &mut Client, server: &mut EndpointDns, now: u64) -> Query {
        let query = query();
        let mut framed = (query.len() as u16).to_be_bytes().to_vec();
        framed.extend_from_slice(&query);
        assert_eq!(
            client
                .sockets
                .get_mut::<tcp::Socket>(client.tcp)
                .send_slice(&framed)
                .unwrap(),
            framed.len()
        );
        client.exchange(server, now);
        server.next_query(now).unwrap().unwrap()
    }

    #[test]
    fn accepted_tcp_question_has_its_full_deadline_after_handshake_delay() {
        let mut server = server();
        let mut client = Client::new();
        connect_client(&mut client, &mut server);
        let pending = send_tcp_query(&mut client, &mut server, 1500);
        assert_eq!(server.pending.get(&pending.token).unwrap().deadline, 3500);
        let answer = success(&pending.bytes);
        // The original implementation aborted at handshake+2000, despite this
        // query having used only 600ms of its own two-second lookup deadline.
        assert!(server.answer(pending.token, &answer, 2100).unwrap());
        assert!(!server.answer(pending.token, &answer, 2100).unwrap());
        client.exchange(&mut server, 2100);
        let socket = client.sockets.get_mut::<tcp::Socket>(client.tcp);
        let mut received = vec![0; answer.len() + 2];
        assert_eq!(socket.recv_slice(&mut received).unwrap(), received.len());
        assert_eq!(&received[2..], answer);
        assert!(!socket.may_recv());
        socket.close();
        client.exchange(&mut server, 2150);
        assert_eq!(
            client.sockets.get::<tcp::Socket>(client.tcp).state(),
            tcp::State::Closed
        );
        server.stop();
        assert_eq!(
            server.answer(pending.token, &answer, 2150),
            Err(Error::Stopped)
        );
        assert!(matches!(server.next_query(2150), Err(Error::Stopped)));
    }

    #[test]
    fn pre_query_deadline_does_not_extend_for_idle_or_trickled_bytes() {
        for trickle in [false, true] {
            let mut server = server();
            let mut client = Client::new();
            connect_client(&mut client, &mut server);
            if trickle {
                // One incomplete length-prefix byte is activity, but it cannot
                // keep an admitted connection alive indefinitely.
                client
                    .sockets
                    .get_mut::<tcp::Socket>(client.tcp)
                    .send_slice(&[0])
                    .unwrap();
                client.exchange(&mut server, 1500);
            }
            assert!(server.next_query(1999).unwrap().is_none());
            assert!(
                server
                    .tcp
                    .iter()
                    .any(|slot| slot.phase == Some(TcpPhase::PreQuery { deadline: 2000 }))
            );
            client.exchange(&mut server, 2000);
            assert!(server.next_query(2000).unwrap().is_none());
            assert!(server.pending.is_empty());
            assert_eq!(
                client.sockets.get::<tcp::Socket>(client.tcp).state(),
                tcp::State::Closed
            );
            assert!(server.tcp.iter().all(|slot| slot.phase.is_none()));
            server.stop();
        }
    }

    #[test]
    fn response_and_fin_drain_have_a_fixed_deadline_when_client_stops_reading() {
        let mut server = server();
        let mut client = Client::new();
        connect_client(&mut client, &mut server);
        let pending = send_tcp_query(&mut client, &mut server, 1500);
        assert!(
            server
                .answer(pending.token, &success(&pending.bytes), 2100)
                .unwrap()
        );
        assert!(
            server
                .tcp
                .iter()
                .any(|slot| slot.phase == Some(TcpPhase::Responding { deadline: 4100 }))
        );
        // No further client packet exchange or ACK. The stack may retransmit,
        // but none of that changes the response/FIN phase deadline.
        let _ = server.poll_packet(3000).unwrap();
        let _ = server.poll_packet(4099).unwrap();
        assert!(
            server
                .tcp
                .iter()
                .any(|slot| slot.phase == Some(TcpPhase::Responding { deadline: 4100 }))
        );
        let _ = server.poll_packet(4100).unwrap();
        assert!(server.pending.is_empty());
        assert!(server.tcp.iter().all(|slot| slot.phase.is_none()));
        assert!(server.tcp.iter().all(|slot| {
            server
                .sockets
                .get::<tcp::Socket>(slot.handle)
                .remote_endpoint()
                .is_none()
        }));
        assert!(server.device.tx.len() <= PACKETS);
        server.stop();
    }

    #[test]
    fn accepted_tcp_question_still_expires_at_its_own_deadline() {
        let mut server = server();
        let mut client = Client::new();
        connect_client(&mut client, &mut server);
        let pending = send_tcp_query(&mut client, &mut server, 1500);
        assert!(server.next_query(3499).unwrap().is_none());
        assert!(server.pending.contains_key(&pending.token));
        assert!(
            !server
                .answer(pending.token, &success(&pending.bytes), 3500)
                .unwrap()
        );
        client.exchange(&mut server, 3500);
        assert!(server.pending.is_empty());
        assert_eq!(
            client.sockets.get::<tcp::Socket>(client.tcp).state(),
            tcp::State::Closed
        );
        assert!(
            !server
                .answer(pending.token, &success(&pending.bytes), 3501)
                .unwrap()
        );
        server.stop();
        assert_eq!(
            server.answer(pending.token, &success(&pending.bytes), 3501),
            Err(Error::Stopped)
        );
        assert!(matches!(server.next_query(3501), Err(Error::Stopped)));
    }
}
