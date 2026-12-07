//! One authorized TCP flow. A single actor drives this stack on monotonic timers, incoming
//! packets and underlay readiness. It owns the connected nonblocking stream until Stop.
use super::{
    Config, HardwareAddress, Interface, IpCidr, MemoryDevice, Route, SocketHandle, SocketSet,
    VecDeque, instant, tcp,
};
use std::{io, net::SocketAddrV4};

/// Implemented by the retained, original account/session/grant/Network owner. Writes or packet
/// queue admissions inside `current` must not block or escape the original generation fence.
pub trait FlowAuthority {
    fn current<T>(&self, action: impl FnOnce() -> io::Result<T>) -> io::Result<T>;
}
/// Success counts are actual byte counts. WouldBlock means definitely zero accepted.
/// Other errors may represent unknown I/O and retire this exact stream without retry.
pub trait FlowStream: io::Read + io::Write {
    fn finish_output(&mut self) -> io::Result<()>;
}
impl FlowStream for std::net::TcpStream {
    fn finish_output(&mut self) -> io::Result<()> {
        self.shutdown(std::net::Shutdown::Write)
    }
}
const BUFFER: usize = 8192;
const MTU: usize = 1280;
// Eight ingress frames can cover the 8 KiB TCP receive buffer at this MTU. Outgoing frames
// still share the existing hard 32-frame queue. DNS keeps its original one-frame capability.
const INGRESS_FRAMES: usize = 8;
struct RouterDevice(MemoryDevice);
impl smoltcp::phy::Device for RouterDevice {
    type RxToken<'a> = super::Receive;
    type TxToken<'a> = super::Transmit<'a>;
    fn receive(
        &mut self,
        time: smoltcp::time::Instant,
    ) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        self.0.receive(time)
    }
    fn transmit(&mut self, time: smoltcp::time::Instant) -> Option<Self::TxToken<'_>> {
        self.0.transmit(time)
    }
    fn capabilities(&self) -> smoltcp::phy::DeviceCapabilities {
        let mut caps = self.0.capabilities();
        caps.max_burst_size = Some(INGRESS_FRAMES);
        caps
    }
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::other(message)
}

/// Parse the initial segment with the same parser used by the real TCP socket before opening
/// any platform connection. The enclosing caller already verified IPv4 framing and the tuple.
pub fn valid_initial_syn(src: std::net::Ipv4Addr, dst: std::net::Ipv4Addr, bytes: &[u8]) -> bool {
    use smoltcp::wire::{IpAddress, TcpControl, TcpPacket, TcpRepr};
    let Ok(packet) = TcpPacket::new_checked(bytes) else {
        return false;
    };
    let Ok(segment) = TcpRepr::parse(
        &packet,
        &IpAddress::from(src),
        &IpAddress::from(dst),
        &smoltcp::phy::ChecksumCapabilities::default(),
    ) else {
        return false;
    };
    segment.control == TcpControl::Syn
        && segment.ack_number.is_none()
        && segment.payload.is_empty()
        && bytes[13] & 0x3f == 2
        && bytes[12] & 0x0f == 0
}

pub struct TcpFlow<A, S> {
    authority: A,
    stream: Option<S>,
    consumer: SocketAddrV4,
    destination: SocketAddrV4,
    iface: Interface,
    dev: RouterDevice,
    sockets: SocketSet<'static>,
    tcp: SocketHandle,
    stopped: bool,
    now: u64,
    sent_fin: bool,
    received_fin: bool,
}
impl<A: FlowAuthority, S: FlowStream> TcpFlow<A, S> {
    /// `stream` must already be connected nonblocking to this exact destination via the reviewed
    /// Network. The enclosing owner bounds flow count and calls stop and joins before replacement.
    pub fn new(
        authority: A,
        stream: S,
        consumer: SocketAddrV4,
        destination: SocketAddrV4,
        seed: u64,
        now: u64,
    ) -> io::Result<Self> {
        if consumer.port() == 0 || destination.port() == 0 || consumer.ip() == destination.ip() {
            return Err(invalid("invalid flow tuple"));
        }
        authority.current(|| Ok(()))?;
        let mut dev = RouterDevice(MemoryDevice {
            rx: VecDeque::new(),
            tx: VecDeque::new(),
            mtu: MTU,
        });
        let mut config = Config::new(HardwareAddress::Ip);
        config.random_seed = seed;
        let mut iface = Interface::new(config, &mut dev, instant(now).map_err(io::Error::other)?);
        let mut address_added = false;
        iface.update_ip_addrs(|a| {
            address_added = a.push(IpCidr::new((*destination.ip()).into(), 32)).is_ok();
        });
        if !address_added {
            return Err(io::Error::other("TCP stack address capacity exhausted"));
        }
        let mut route_added = false;
        iface.routes_mut().update(|r| {
            route_added = r
                .push(Route {
                    cidr: IpCidr::new((*consumer.ip()).into(), 32),
                    via_router: (*consumer.ip()).into(),
                    preferred_until: None,
                    expires_at: None,
                })
                .is_ok();
        });
        if !route_added {
            return Err(io::Error::other("TCP stack route capacity exhausted"));
        }
        let buf = || tcp::SocketBuffer::new(vec![0; BUFFER]);
        let mut socket = tcp::Socket::new(buf(), buf());
        socket
            .listen((*destination.ip(), destination.port()))
            .map_err(io::Error::other)?;
        let mut sockets = SocketSet::new(Vec::new());
        let tcp = sockets.add(socket);
        Ok(Self {
            authority,
            stream: Some(stream),
            consumer,
            destination,
            iface,
            dev,
            sockets,
            tcp,
            stopped: false,
            now,
            sent_fin: false,
            received_fin: false,
        })
    }
    /// Packet bytes came from the original counted Provider lease. Accepted means that the
    /// bounded stack took ownership of the segment; smoltcp handles checksum, ordering, ACK and retransmit.
    pub fn ingest(&mut self, p: &[u8], now: u64) -> io::Result<bool> {
        if self.stream.is_none() {
            return Err(invalid("stopped"));
        }
        let eligible = (40..=MTU).contains(&p.len())
            && p[0] == 0x45
            && p[9] == 6
            && p[8] > 1
            && usize::from(u16::from_be_bytes([p[2], p[3]])) == p.len()
            && u16::from_be_bytes([p[6], p[7]]) & 0xbfff == 0
            && p[12..16] == self.consumer.ip().octets()
            && p[16..20] == self.destination.ip().octets()
            && p[20..22] == self.consumer.port().to_be_bytes()
            && p[22..24] == self.destination.port().to_be_bytes();
        if !eligible {
            return Ok(false);
        }
        if self.dev.0.rx.len() >= INGRESS_FRAMES {
            return Ok(false);
        }
        self.dev.0.rx.push_back(p.to_vec());
        self.step(now)?;
        Ok(true)
    }
    pub fn step(&mut self, now: u64) -> io::Result<()> {
        let result = self.authority.current(|| {
            if self.stopped {
                return Err(invalid("stopped"));
            }
            let Some(stream) = self.stream.as_mut() else {
                return Ok(());
            };
            if now < self.now {
                return Err(invalid("nonmonotonic time"));
            }
            self.now = now;
            let time = instant(now).map_err(io::Error::other)?;
            self.iface.poll(time, &mut self.dev, &mut self.sockets);
            let tcp = self.sockets.get_mut::<tcp::Socket>(self.tcp);
            if tcp.can_recv() {
                tcp.recv(|data| match stream.write(data) {
                    Ok(count) if count <= data.len() => (count, Ok(())),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => (0, Ok(())),
                    Err(e) => (0, Err(e)),
                    _ => (0, Err(invalid("invalid write count"))),
                })
                .map_err(io::Error::other)??;
            }
            if !self.sent_fin
                && tcp.recv_queue() == 0
                && matches!(
                    tcp.state(),
                    tcp::State::CloseWait
                        | tcp::State::Closing
                        | tcp::State::LastAck
                        | tcp::State::TimeWait
                )
            {
                stream.finish_output()?;
                self.sent_fin = true;
            }
            if !self.received_fin && tcp.can_send() {
                let mut buf = [0; BUFFER];
                let cap = tcp.send_capacity() - tcp.send_queue();
                match stream.read(&mut buf[..cap]) {
                    Ok(0) => {
                        self.received_fin = true;
                        tcp.close()
                    }
                    Ok(n) if n <= cap => {
                        if tcp.send_slice(&buf[..n]).map_err(io::Error::other)? != n {
                            return Err(invalid("short stack enqueue"));
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                    _ => return Err(invalid("invalid read count")),
                }
            }
            self.iface
                .poll_egress(time, &mut self.dev, &mut self.sockets);
            Ok(())
        });
        if result.is_err() {
            self.stop()
        } else if self.sockets.get::<tcp::Socket>(self.tcp).state() == tcp::State::Closed {
            // Preserve terminal control packets for generation-fenced handoff.
            self.stream.take();
        }
        result
    }
    /// Submit immediately to the same Provider lane. An error retires the flow; never replay an
    /// ambiguous submission. Nothing is returned to an unfenced caller for later publication.
    pub fn publish(&mut self, submit: impl FnOnce(&[u8]) -> io::Result<()>) -> io::Result<bool> {
        let result = self.authority.current(|| {
            if self.stopped {
                return Err(invalid("stopped"));
            }
            let Some(p) = self.dev.0.tx.pop_front() else {
                return Ok(false);
            };
            submit(&p)?;
            Ok(true)
        });
        if result.is_err() {
            self.stop()
        }
        result
    }
    #[cfg(test)]
    pub(super) fn pending_return(&self) -> bool {
        !self.dev.0.tx.is_empty()
    }
    pub fn drained(&self) -> bool {
        self.sockets.get::<tcp::Socket>(self.tcp).state() == tcp::State::Closed
            && self.dev.0.tx.is_empty()
    }
    pub fn stop(&mut self) {
        self.stopped = true;
        self.stream.take();
        self.sockets.get_mut::<tcp::Socket>(self.tcp).abort();
        self.dev.0.rx.clear();
        self.dev.0.tx.clear();
    }
}
