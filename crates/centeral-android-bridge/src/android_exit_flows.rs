//! One serial owner, one original incoming lane and one original platform Network.
use super::android_exit_ipv4::{ExitFlowKey, Ipv4ExitPolicy, PacketError, Transport};
use centeral_sdk::device_dns::subnet_tcp::{FlowAuthority, FlowStream, TcpFlow, valid_initial_syn};
use centeral_sdk::vpn_packet_lane::{IncomingVpnPacketBinding, MAX_PACKETS};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{Ipv4Addr, SocketAddrV4},
};

const MAX_FLOWS: usize = 32;
const UDP_HEADER: usize = 8;
const MAX_UDP_PAYLOAD: usize = 1280 - 20 - UDP_HEADER;
const IDLE_MS: u64 = 120_000;

pub(super) trait ConnectedDatagram {
    // An oversized datagram must be consumed and dropped, not truncated and returned.
    fn receive(&mut self, output: &mut [u8]) -> io::Result<usize>;
    fn send(&mut self, payload: &[u8]) -> io::Result<()>;
}

pub(super) trait OriginalNetwork: Clone + FlowAuthority {
    type Tcp: FlowStream;
    type Udp: ConnectedDatagram;

    // None means this exact nonblocking connect was started or is still pending.
    // Retry probes the same owned attempt. No implicit replacement socket is allowed.
    fn tcp(&self, flow: ExitFlowKey) -> io::Result<Option<Self::Tcp>>;
    fn udp(&self, destination: SocketAddrV4) -> io::Result<Self::Udp>;
    fn cancel_connect(&self, flow: ExitFlowKey);
}

enum Socket<N: OriginalNetwork> {
    Connecting { first: Vec<u8>, seed: u64 },
    Tcp(Box<TcpFlow<N, N::Tcp>>),
    Udp(N::Udp),
}

pub(super) struct AndroidExitFlows<N: OriginalNetwork> {
    platform: N,
    policy: Ipv4ExitPolicy,
    expiry: u64,
    poll_after: Option<ExitFlowKey>,
    flows: BTreeMap<ExitFlowKey, (u64, Socket<N>)>,
}

impl<N: OriginalNetwork> AndroidExitFlows<N> {
    pub(super) fn new(
        platform: N,
        binding: &IncomingVpnPacketBinding,
        protected: BTreeSet<Ipv4Addr>,
    ) -> Result<Self, PacketError> {
        Ok(Self {
            platform,
            policy: Ipv4ExitPolicy::new(binding, protected)?,
            expiry: binding.admission.approval.grant.expires_at_unix_seconds,
            poll_after: None,
            flows: BTreeMap::new(),
        })
    }

    pub(super) fn policy(&self) -> &Ipv4ExitPolicy {
        &self.policy
    }

    pub(super) fn receive(
        &mut self,
        bytes: &[u8],
        unix: u64,
        tick: u64,
        tcp_seed: u64,
    ) -> io::Result<()> {
        self.live(unix)?;
        let Ok(packet) = self.policy.ingress(bytes, unix) else {
            return Ok(());
        };
        if self.policy.system_dns_endpoint().is_some() && packet.key.destination.port() == 53 {
            return Ok(()); // All admitted proxy packets must reach the DNS actor, never an egress socket.
        }
        let key = packet.key;
        let existing = self.flows.remove(&key);
        let previous = existing.as_ref().map_or(tick, |(last, _)| *last);
        let platform = &self.platform;
        let socket = match existing {
            Some((_, socket)) => socket,
            None if self.flows.len() == MAX_FLOWS => return Ok(()),
            None if key.transport == Transport::Udp => {
                match platform.current(|| platform.udp(key.destination)) {
                    Ok(socket) => Socket::Udp(socket),
                    Err(_) => return Ok(()),
                }
            }
            None if valid_initial_syn(
                *key.client.ip(),
                *key.destination.ip(),
                packet.transport_bytes,
            ) =>
            {
                Socket::Connecting {
                    first: bytes.to_vec(),
                    seed: tcp_seed,
                }
            }
            None => return Ok(()),
        };
        let mut socket = socket;
        let result = match &mut socket {
            Socket::Connecting { .. } => Ok(()),
            Socket::Tcp(flow) => flow.ingest(bytes, tick).map(|_| ()),
            Socket::Udp(socket) => {
                platform.current(|| socket.send(&packet.transport_bytes[UDP_HEADER..]))
            }
        };
        if result.is_ok() || result.is_err_and(|err| err.kind() == io::ErrorKind::WouldBlock) {
            let last = if matches!(socket, Socket::Connecting { .. }) {
                previous
            } else {
                tick
            };
            self.flows.insert(key, (last, socket));
        }
        Ok(())
    }

    pub(super) fn step(
        &mut self,
        unix: u64,
        tick: u64,
        publish: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        self.step_budget(unix, tick, MAX_PACKETS, publish)
    }

    pub(super) fn step_budget(
        &mut self,
        unix: u64,
        tick: u64,
        budget: usize,
        mut publish: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        self.live(unix)?;
        let platform = &self.platform;
        let policy = &self.policy;
        // Provider output failure is session-terminal. Its submission may be ambiguous, so no retry.
        let mut publication_failed = None;
        let mut ordered: Vec<_> = self.flows.keys().copied().collect();
        if let Some(previous) = self.poll_after {
            let next = ordered.partition_point(|key| *key <= previous);
            ordered.rotate_left(next);
        }
        let selected: BTreeSet<_> = ordered.iter().copied().take(budget).collect();
        self.poll_after = ordered.get(selected.len().saturating_sub(1)).copied();
        self.flows.retain(|key, (last, flow)| {
            if tick.saturating_sub(*last) >= IDLE_MS || publication_failed.is_some() {
                if matches!(flow, Socket::Connecting { .. }) {
                    platform.cancel_connect(*key);
                }
                return false;
            }
            if !selected.contains(key) {
                return true;
            }
            if let Socket::Connecting { first, seed } = flow {
                match platform.current(|| platform.tcp(*key)) {
                    Ok(None) => return true,
                    Err(_) => {
                        platform.cancel_connect(*key);
                        return false;
                    }
                    Ok(Some(stream)) => {
                        let Ok(mut connected) = TcpFlow::new(
                            platform.clone(),
                            stream,
                            key.client,
                            key.destination,
                            *seed,
                            *last,
                        ) else {
                            return false;
                        };
                        if !matches!(connected.ingest(first, tick), Ok(true)) {
                            return false;
                        }
                        *flow = Socket::Tcp(Box::new(connected));
                    }
                }
            }
            let mut submit = |bytes: &[u8]| {
                policy
                    .reply_for(bytes, *key, unix)
                    .map_err(|_| io::Error::other("invalid exit egress packet"))?;
                if let Err(error) = publish(bytes) {
                    publication_failed = Some(error.kind());
                    return Err(error);
                }
                *last = tick;
                Ok(())
            };
            match flow {
                Socket::Connecting { .. } => unreachable!("settled or returned above"),
                Socket::Tcp(flow) => {
                    flow.step(tick).is_ok() && flow.publish(&mut submit).is_ok() && !flow.drained()
                }
                Socket::Udp(socket) => {
                    let mut output = [0; MAX_UDP_PAYLOAD];
                    match platform.current(|| {
                        let count = socket.receive(&mut output)?;
                        let payload = output
                            .get(..count)
                            .ok_or_else(|| io::Error::other("invalid datagram length"))?;
                        let packet = policy
                            .udp_reply(*key, payload, unix)
                            .map_err(|_| io::Error::other("invalid datagram scope"))?;
                        submit(&packet)
                    }) {
                        Ok(()) => true,
                        Err(err) => err.kind() == io::ErrorKind::WouldBlock,
                    }
                }
            }
        });
        if let Some(kind) = publication_failed {
            self.clear();
            return Err(io::Error::new(kind, "exit lane publication failed"));
        }
        Ok(())
    }

    fn live(&mut self, unix: u64) -> io::Result<()> {
        let check = if unix >= self.expiry {
            Err(io::Error::other("exit grant expired"))
        } else {
            self.platform.current(|| Ok(()))
        };
        if check.is_err() {
            self.clear();
        }
        check
    }

    fn clear(&mut self) {
        for (key, (_, flow)) in std::mem::take(&mut self.flows) {
            if matches!(flow, Socket::Connecting { .. }) {
                self.platform.cancel_connect(key);
            }
        }
    }
}

impl<N: OriginalNetwork> Drop for AndroidExitFlows<N> {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::android_exit_ipv4::{checksum, transport_sum};
    use centeral_sdk::protocol::SessionPeerRecord;
    use centeral_sdk::vpn::{ExitDestinationPolicy::InternetOnly, ExitNetwork, ExitNodeGrant};
    use centeral_sdk::vpn_packet_lane::{IncomingVpnPacketAdmission, IncomingVpnPacketApproval};
    use std::cell::{Cell, RefCell};
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::rc::Rc;
    use std::time::Duration;

    struct ShortStream(TcpStream);
    impl Read for ShortStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read(buf)
        }
    }
    impl Write for ShortStream {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.write(&data[..data.len().min(2)])
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl FlowStream for ShortStream {
        fn finish_output(&mut self) -> io::Result<()> {
            self.0.shutdown(Shutdown::Write)
        }
    }
    struct NoDatagrams;
    impl ConnectedDatagram for NoDatagrams {
        fn receive(&mut self, _: &mut [u8]) -> io::Result<usize> {
            unreachable!()
        }
        fn send(&mut self, _: &[u8]) -> io::Result<()> {
            unreachable!()
        }
    }
    #[derive(Clone)]
    struct Loopback {
        original: Rc<RefCell<Option<ShortStream>>>,
        probes: Rc<Cell<usize>>,
        cancels: Rc<Cell<usize>>,
    }
    impl FlowAuthority for Loopback {
        fn current<T>(&self, action: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
            action()
        }
    }
    impl OriginalNetwork for Loopback {
        type Tcp = ShortStream;
        type Udp = NoDatagrams;
        fn tcp(&self, _: ExitFlowKey) -> io::Result<Option<Self::Tcp>> {
            let before = self.probes.get();
            self.probes.set(before + 1);
            if before == 0 {
                Ok(None)
            } else {
                Ok(Some(
                    self.original
                        .borrow_mut()
                        .take()
                        .expect("only original connect"),
                ))
            }
        }
        fn udp(&self, _: SocketAddrV4) -> io::Result<Self::Udp> {
            unreachable!()
        }
        fn cancel_connect(&self, _: ExitFlowKey) {
            self.cancels.set(self.cancels.get() + 1);
            self.original.borrow_mut().take();
        }
    }
    fn binding(client: Ipv4Addr) -> IncomingVpnPacketBinding {
        let peer = SessionPeerRecord {
            session_id: "owned".into(),
            account_public_key: "22".repeat(32),
            device_id: "33".repeat(32),
            initiated_by_local: false,
        };
        IncomingVpnPacketBinding {
            version: 1,
            admission: IncomingVpnPacketAdmission {
                admission_id: "44".repeat(16),
                approval: IncomingVpnPacketApproval {
                    account_public_key: "11".repeat(32),
                    session_id: peer.session_id.clone(),
                    peer: peer.clone(),
                    grant: ExitNodeGrant {
                        grant_id: "owned".into(),
                        account_public_key: peer.account_public_key,
                        device_id: peer.device_id,
                        expires_at_unix_seconds: 100,
                        destination_policy: InternetOnly,
                        dns_service: None,
                    },
                    network: ExitNetwork {
                        mtu: 1280,
                        ipv4: client,
                        ipv6: None,
                        dns: vec![Ipv4Addr::new(1, 1, 1, 1).into()],
                        dns_service: None,
                    },
                },
            },
            handshake_nonce: "55".repeat(16),
            access: InternetOnly,
            after_sequence: 1,
        }
    }
    fn segment(tuple: ExitFlowKey, seq: u32, ack: u32, flags: u8, data: &[u8]) -> Vec<u8> {
        let mut packet = vec![0; 40 + data.len()];
        packet[0] = 0x45;
        packet[2..4].copy_from_slice(&((40 + data.len()) as u16).to_be_bytes());
        packet[6] = 0x40;
        packet[8] = 64;
        packet[9] = 6;
        packet[12..16].copy_from_slice(&tuple.client.ip().octets());
        packet[16..20].copy_from_slice(&tuple.destination.ip().octets());
        let ip_sum = checksum(&packet[..20], 0);
        packet[10..12].copy_from_slice(&ip_sum.to_be_bytes());
        packet[20..22].copy_from_slice(&tuple.client.port().to_be_bytes());
        packet[22..24].copy_from_slice(&tuple.destination.port().to_be_bytes());
        packet[24..28].copy_from_slice(&seq.to_be_bytes());
        packet[28..32].copy_from_slice(&ack.to_be_bytes());
        packet[32] = 0x50;
        packet[33] = flags;
        packet[34..36].copy_from_slice(&8192u16.to_be_bytes());
        packet[40..].copy_from_slice(data);
        let sum = checksum(
            &packet[20..],
            transport_sum(
                *tuple.client.ip(),
                *tuple.destination.ip(),
                6,
                20 + data.len(),
            ),
        );
        packet[36..38].copy_from_slice(&sum.to_be_bytes());
        packet
    }

    #[test]
    fn single_syn_opens_original_loopback_with_no_retry_and_drains_short_write_fin() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let connection = TcpStream::connect(server.local_addr().unwrap()).unwrap();
        let (mut peer, _) = server.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        connection.set_nonblocking(true).unwrap();
        let platform = Loopback {
            original: Rc::new(RefCell::new(Some(ShortStream(connection)))),
            probes: Rc::new(Cell::new(0)),
            cancels: Rc::new(Cell::new(0)),
        };
        let flow = ExitFlowKey {
            client: "100.90.0.2:42000".parse().unwrap(),
            destination: "1.1.1.1:443".parse().unwrap(),
            transport: Transport::Tcp,
        };
        let mut owner = AndroidExitFlows::new(
            platform.clone(),
            &binding(*flow.client.ip()),
            BTreeSet::new(),
        )
        .unwrap();
        let mut returned = Vec::new();
        let mut submit = |bytes: &[u8]| {
            returned.push(bytes.to_vec());
            Ok(())
        };
        owner
            .receive(&segment(flow, 100, 0, 0x02, &[]), 1, 1, 5)
            .unwrap();
        owner.step(1, 2, &mut submit).unwrap();
        owner.step(1, 3, &mut submit).unwrap();
        drop(submit);
        assert_eq!(
            returned.len(),
            1,
            "one SYN must produce one SYN-ACK without retransmit"
        );
        assert_eq!(platform.probes.get(), 2);
        let synack = &returned[0];
        assert_eq!(synack[33] & 0x12, 0x12);
        assert_eq!(u32::from_be_bytes(synack[28..32].try_into().unwrap()), 101);
        let ack = u32::from_be_bytes(synack[24..28].try_into().unwrap()).wrapping_add(1);
        owner
            .receive(&segment(flow, 101, ack, 0x10, &[]), 1, 4, 5)
            .unwrap();
        owner
            .receive(&segment(flow, 101, ack, 0x19, b"request"), 1, 5, 5)
            .unwrap();
        for tick in 6..15 {
            owner.step(1, tick, |_| Ok(())).unwrap();
        }
        let mut received = Vec::new();
        peer.read_to_end(&mut received).unwrap();
        assert_eq!(received, b"request");
        peer.write_all(b"final reply").unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        let mut reply = Vec::new();
        let mut replied_fin = false;
        for tick in 15..150 {
            owner
                .step(1, tick, |packet| {
                    let header_len = (packet[32] >> 4) as usize * 4;
                    reply.extend_from_slice(&packet[20 + header_len..]);
                    replied_fin |= packet[33] & 1 != 0;
                    Ok(())
                })
                .unwrap();
            if replied_fin {
                break;
            }
        }
        assert_eq!(reply, b"final reply");
        assert!(replied_fin);
        assert_eq!(platform.probes.get(), 2);
        assert_eq!(platform.cancels.get(), 0);
    }
}
