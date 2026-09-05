use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use tokio::sync::mpsc;

use super::runtime::RuntimeHandle;
use crate::error::{Result, UdxError};

// The socket receive loop sits in front of the stream processor's reliability
// and receive-window logic. Keep the reliable-stream ingress queue finite so a
// UDP flood cannot allocate memory indefinitely before the processor gets a
// chance to reject or reorder packets. Missing UDX packets are retransmitted.
pub(crate) const MAX_STREAM_INGRESS_BACKLOG: usize = 4096;
pub(crate) const MAX_FALLBACK_BACKLOG: usize = 1024;
const MAX_UNRELIABLE_SEND_BACKLOG: usize = 4096;
const MAX_STREAM_WATCH_BACKLOG: usize = 8;
static NEXT_SOCKET_ID: AtomicU64 = AtomicU64::new(1);

/// Socket creation/bind options corresponding to `udx-native`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UdxSocketOptions {
    /// Set `IPV6_V6ONLY` when binding an IPv6 socket.
    pub ipv6_only: bool,
    /// Enable `SO_REUSEADDR` before bind.
    pub reuse_address: bool,
}

/// Point-in-time UDP traffic counters for one UDX socket.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UdxSocketStats {
    pub bytes_transmitted: u64,
    pub packets_transmitted: u64,
    pub bytes_received: u64,
    pub packets_received: u64,
    /// Kernel-reported receive drops when available. Current libudx exposes an
    /// unknown `-1` sentinel; Rust represents the same state as `None`.
    pub packets_dropped_by_kernel: Option<u64>,
    /// Packets dropped by bounded Rust ingress queues before stream processing.
    /// This is separate from libuv's platform-specific kernel-drop counter.
    pub packets_dropped_by_backpressure: u64,
}

struct SocketCounters {
    bytes_tx: AtomicU64,
    packets_tx: AtomicU64,
    bytes_rx: AtomicU64,
    packets_rx: AtomicU64,
    backpressure_drops: AtomicU64,
}

impl SocketCounters {
    fn new() -> Self {
        Self {
            bytes_tx: AtomicU64::new(0),
            packets_tx: AtomicU64::new(0),
            bytes_rx: AtomicU64::new(0),
            packets_rx: AtomicU64::new(0),
            backpressure_drops: AtomicU64::new(0),
        }
    }

    fn record_send(&self, runtime: &RuntimeHandle, bytes: usize) {
        self.bytes_tx.fetch_add(bytes as u64, Ordering::Relaxed);
        self.packets_tx.fetch_add(1, Ordering::Relaxed);
        runtime.bytes_tx.fetch_add(bytes as u64, Ordering::Relaxed);
        runtime.packets_tx.fetch_add(1, Ordering::Relaxed);
    }

    fn record_recv(&self, runtime: &RuntimeHandle, bytes: usize) {
        self.bytes_rx.fetch_add(bytes as u64, Ordering::Relaxed);
        self.packets_rx.fetch_add(1, Ordering::Relaxed);
        runtime.bytes_rx.fetch_add(bytes as u64, Ordering::Relaxed);
        runtime.packets_rx.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> UdxSocketStats {
        UdxSocketStats {
            bytes_transmitted: self.bytes_tx.load(Ordering::Relaxed),
            packets_transmitted: self.packets_tx.load(Ordering::Relaxed),
            bytes_received: self.bytes_rx.load(Ordering::Relaxed),
            packets_received: self.packets_rx.load(Ordering::Relaxed),
            packets_dropped_by_kernel: None,
            packets_dropped_by_backpressure: self.backpressure_drops.load(Ordering::Relaxed),
        }
    }
}

type StreamWatchers = Arc<Mutex<HashMap<u32, (u64, mpsc::Sender<Datagram>)>>>;

struct OutboundDatagram {
    data: Vec<u8>,
    addr: SocketAddr,
    ttl: Option<u32>,
}

/// An incoming unreliable datagram received on a [`UdxSocket`].
#[derive(Debug, Clone)]
pub struct Datagram {
    /// Raw payload bytes.
    pub data: Vec<u8>,
    /// Source address of the datagram.
    pub addr: SocketAddr,
}

/// Temporary subscription for packets addressed to one local UDX stream ID.
///
/// A watch is useful during connection handshakes, before the remote stream ID
/// is known and a full [`super::stream::UdxStream`] can be connected. Packets
/// are consumed before the socket's generic datagram fallback and only their
/// source address/raw bytes are exposed. Once the real stream registers the
/// same ID, normal stream demultiplexing takes priority automatically.
pub struct UdxStreamWatch {
    local_id: u32,
    token: u64,
    watchers: StreamWatchers,
    rx: mpsc::Receiver<Datagram>,
}

impl UdxStreamWatch {
    /// Wait for the next UDX packet addressed to the watched stream ID.
    pub async fn recv(&mut self) -> Option<Datagram> {
        self.rx.recv().await
    }

    /// Try to receive a queued packet without waiting.
    pub fn try_recv(&mut self) -> std::result::Result<Datagram, mpsc::error::TryRecvError> {
        self.rx.try_recv()
    }
}

impl Drop for UdxStreamWatch {
    fn drop(&mut self) {
        let mut watchers = self.watchers.lock().unwrap_or_else(|e| e.into_inner());
        if watchers
            .get(&self.local_id)
            .is_some_and(|(token, _)| *token == self.token)
        {
            watchers.remove(&self.local_id);
        }
    }
}

struct UdxSocketInner {
    id: u64,
    options: UdxSocketOptions,
    runtime: Arc<RuntimeHandle>,
    counters: Arc<SocketCounters>,
    closed: AtomicBool,
    udp: Mutex<Option<Arc<tokio::net::UdpSocket>>>,
    send_lock: Arc<Mutex<()>>,
    send_tx: OnceLock<mpsc::Sender<OutboundDatagram>>,
    send_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    recv_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    streams: Arc<Mutex<HashMap<u32, mpsc::Sender<super::stream::IncomingPacket>>>>,
    stream_watchers: StreamWatchers,
    next_watch_token: AtomicU64,
    fallback_txs: Arc<Mutex<Vec<mpsc::UnboundedSender<Datagram>>>>,
    bounded_fallback_txs: Arc<Mutex<Vec<mpsc::Sender<Datagram>>>>,
}

impl UdxSocketInner {
    fn new(options: UdxSocketOptions, runtime: Arc<RuntimeHandle>) -> Self {
        Self {
            id: NEXT_SOCKET_ID.fetch_add(1, Ordering::Relaxed),
            options,
            runtime,
            counters: Arc::new(SocketCounters::new()),
            closed: AtomicBool::new(false),
            udp: Mutex::new(None),
            send_lock: Arc::new(Mutex::new(())),
            send_tx: OnceLock::new(),
            send_task: Mutex::new(None),
            recv_task: Mutex::new(None),
            streams: Arc::new(Mutex::new(HashMap::new())),
            stream_watchers: Arc::new(Mutex::new(HashMap::new())),
            next_watch_token: AtomicU64::new(1),
            fallback_txs: Arc::new(Mutex::new(Vec::new())),
            bounded_fallback_txs: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn udp_arc(&self) -> Result<Arc<tokio::net::UdpSocket>> {
        self.udp
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .cloned()
            .ok_or_else(|| UdxError::Io(std::io::Error::other("socket not bound")))
    }

    fn ensure_recv_loop(&self) -> Result<()> {
        let mut guard = self.recv_task.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref handle) = *guard
            && !handle.is_finished()
        {
            return Ok(());
        }

        let udp = self.udp_arc()?;
        let socket_id = self.id;
        let streams = Arc::clone(&self.streams);
        let stream_watchers = Arc::clone(&self.stream_watchers);
        let fallback_txs = Arc::clone(&self.fallback_txs);
        let bounded_fallback_txs = Arc::clone(&self.bounded_fallback_txs);
        let counters = Arc::clone(&self.counters);
        let runtime = Arc::clone(&self.runtime);

        let handle = tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            while let Ok((len, addr)) = udp.recv_from(&mut buf).await {
                counters.record_recv(&runtime, len);
                let packet = buf[..len].to_vec();

                if len >= super::header::HEADER_SIZE
                    && let Ok(hdr) = super::header::Header::decode(&packet)
                {
                    let stream_tx = streams
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&hdr.remote_id)
                        .cloned();
                    if let Some(tx) = stream_tx {
                        // A full reliable ingress queue means the processor
                        // is already behind. Drop this UDP packet rather
                        // than allowing an unbounded allocation; UDX will
                        // recover it through retransmission if needed.
                        if matches!(
                            tx.try_send(super::stream::IncomingPacket {
                                data: packet,
                                addr,
                                socket_id,
                            }),
                            Err(mpsc::error::TrySendError::Full(_))
                        ) {
                            counters.backpressure_drops.fetch_add(1, Ordering::Relaxed);
                        }
                        continue;
                    }

                    let watcher_tx = stream_watchers
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&hdr.remote_id)
                        .map(|(_, tx)| tx.clone());
                    if let Some(tx) = watcher_tx {
                        match tx.try_send(Datagram {
                            data: packet.clone(),
                            addr,
                        }) {
                            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => continue,
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                stream_watchers
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&hdr.remote_id);
                            }
                        }
                    }
                }

                let mut guard = fallback_txs.lock().unwrap_or_else(|e| e.into_inner());
                guard.retain(|tx| {
                    tx.send(Datagram {
                        data: packet.clone(),
                        addr,
                    })
                    .is_ok()
                });
                drop(guard);

                let mut guard = bounded_fallback_txs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.retain(|tx| {
                    match tx.try_send(Datagram {
                        data: packet.clone(),
                        addr,
                    }) {
                        Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => true,
                        Err(mpsc::error::TrySendError::Closed(_)) => false,
                    }
                });
            }
        });

        *guard = Some(handle);
        Ok(())
    }

    fn ensure_send_loop(&self) -> Result<&mpsc::Sender<OutboundDatagram>> {
        if let Some(tx) = self.send_tx.get() {
            return Ok(tx);
        }

        let sender = SocketSender {
            udp: self.udp_arc()?,
            send_lock: Arc::clone(&self.send_lock),
            counters: Arc::clone(&self.counters),
            runtime: Arc::clone(&self.runtime),
            stream_counters: None,
            socket_id: self.id,
        };
        let (tx, mut rx) = mpsc::channel::<OutboundDatagram>(MAX_UNRELIABLE_SEND_BACKLOG);
        let handle = tokio::spawn(async move {
            while let Some(datagram) = rx.recv().await {
                let result = match datagram.ttl {
                    Some(ttl) => {
                        sender
                            .send_to_with_ttl(&datagram.data, datagram.addr, ttl)
                            .await
                    }
                    None => sender.send_to(&datagram.data, datagram.addr).await,
                };
                if let Err(err) = result {
                    tracing::trace!(%err, addr = %datagram.addr, "unreliable UDP send failed");
                }
            }
        });

        if self.send_tx.set(tx).is_err() {
            handle.abort();
        } else {
            *self.send_task.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        }

        self.send_tx
            .get()
            .ok_or_else(|| UdxError::Io(std::io::Error::other("failed to initialize send worker")))
    }

    fn close_impl(&self) {
        self.closed.store(true, Ordering::Release);
        if let Ok(mut guard) = self.send_task.lock()
            && let Some(handle) = guard.take()
        {
            handle.abort();
        }
        if let Ok(mut guard) = self.recv_task.lock()
            && let Some(handle) = guard.take()
        {
            handle.abort();
        }
        self.streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.stream_watchers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.fallback_txs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.bounded_fallback_txs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.udp.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

#[derive(Clone)]
pub(crate) struct SocketSender {
    udp: Arc<tokio::net::UdpSocket>,
    send_lock: Arc<Mutex<()>>,
    counters: Arc<SocketCounters>,
    runtime: Arc<RuntimeHandle>,
    stream_counters: Option<Arc<super::stream::StreamTrafficCounters>>,
    pub(crate) socket_id: u64,
}

impl SocketSender {
    pub(crate) fn is_ipv6(&self) -> bool {
        self.udp.local_addr().is_ok_and(|addr| addr.is_ipv6())
    }

    /// Query the kernel route MTU the same way current libudx does: create a
    /// temporary UDP route socket, connect it to the destination, then read
    /// IP_MTU/IPV6_MTU. Apple libudx deliberately skips this pre-cap, so the
    /// safe Rust implementation does the same on targets without these opts.
    pub(crate) fn link_mtu(&self, addr: SocketAddr) -> Option<usize> {
        link_mtu(addr)
    }

    pub(crate) fn with_stream_counters(
        mut self,
        counters: Arc<super::stream::StreamTrafficCounters>,
    ) -> Self {
        self.stream_counters = Some(counters);
        self
    }

    fn record_send(&self, bytes: usize) {
        self.counters.record_send(&self.runtime, bytes);
        if let Some(counters) = &self.stream_counters {
            counters.record_send(bytes);
        }
    }

    pub(crate) fn try_send_to(&self, data: &[u8], addr: SocketAddr) -> std::io::Result<usize> {
        let result = {
            let _guard = self.send_lock.lock().unwrap_or_else(|e| e.into_inner());
            self.udp.try_send_to(data, addr)
        };
        if let Ok(bytes) = result {
            self.record_send(bytes);
        }
        result
    }

    pub(crate) async fn send_to(&self, data: &[u8], addr: SocketAddr) -> std::io::Result<usize> {
        loop {
            let result = {
                let _guard = self.send_lock.lock().unwrap_or_else(|e| e.into_inner());
                self.udp.try_send_to(data, addr)
            };
            match result {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => self.udp.writable().await?,
                Ok(bytes) => {
                    self.record_send(bytes);
                    return Ok(bytes);
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn send_to_with_ttl(
        &self,
        data: &[u8],
        addr: SocketAddr,
        ttl: u32,
    ) -> std::io::Result<usize> {
        loop {
            let result = {
                let _guard = self.send_lock.lock().unwrap_or_else(|e| e.into_inner());
                let previous_ttl = self.udp.ttl()?;
                self.udp.set_ttl(ttl)?;
                let send_result = self.udp.try_send_to(data, addr);
                let restore_result = self.udp.set_ttl(previous_ttl);
                restore_result?;
                send_result
            };
            match result {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => self.udp.writable().await?,
                Ok(bytes) => {
                    self.record_send(bytes);
                    return Ok(bytes);
                }
                Err(error) => return Err(error),
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn link_mtu(addr: SocketAddr) -> Option<usize> {
    let domain = if addr.is_ipv6() {
        socket2::Domain::IPV6
    } else {
        socket2::Domain::IPV4
    };
    let socket =
        socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP)).ok()?;
    socket.connect(&socket2::SockAddr::from(addr)).ok()?;
    let mtu = if addr.is_ipv6() {
        rustix::net::sockopt::ipv6_mtu(&socket).ok()?
    } else {
        rustix::net::sockopt::ip_mtu(&socket).ok()?
    };
    usize::try_from(mtu).ok()
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn link_mtu(_addr: SocketAddr) -> Option<usize> {
    None
}

impl Drop for UdxSocketInner {
    fn drop(&mut self) {
        self.close_impl();
    }
}

/// A UDP socket used for UDX stream transport and unreliable datagrams.
///
/// `UdxSocket` is a cheap-clone handle: cloning it increments a reference
/// count and all clones share the same underlying UDP socket. The socket is
/// closed (receive loop aborted) when the *last* clone is dropped.
///
/// Incoming packets are demultiplexed: UDX stream packets (identified by
/// header magic + stream ID) are routed to the owning [`super::stream::UdxStream`],
/// while non-UDX packets are delivered as [`Datagram`]s via [`recv_start`](Self::recv_start).
#[derive(Clone)]
pub struct UdxSocket {
    inner: Arc<UdxSocketInner>,
}

impl std::fmt::Debug for UdxSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UdxSocket")
            .field("id", &self.inner.id)
            .field("closed", &self.inner.closed.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl UdxSocket {
    pub(crate) fn new(options: UdxSocketOptions, runtime: Arc<RuntimeHandle>) -> Self {
        Self {
            inner: Arc::new(UdxSocketInner::new(options, runtime)),
        }
    }

    /// Return this socket's pre-bind options.
    pub fn options(&self) -> UdxSocketOptions {
        self.inner.options
    }

    /// Return current UDP traffic counters for this socket.
    pub fn stats(&self) -> UdxSocketStats {
        self.inner.counters.snapshot()
    }

    /// Whether the socket currently owns a bound UDP handle.
    pub fn bound(&self) -> bool {
        !self.inner.closed.load(Ordering::Acquire)
            && self
                .inner
                .udp
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
    }

    /// Whether the socket has been explicitly closed.
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }

    /// Number of live UDX stream registrations currently using this socket.
    pub fn stream_count(&self) -> usize {
        self.inner
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|tx| !tx.is_closed())
            .count()
    }

    /// Whether no live UDX streams currently use this socket.
    pub fn idle(&self) -> bool {
        self.stream_count() == 0
    }

    /// Whether at least one live UDX stream currently uses this socket.
    pub fn busy(&self) -> bool {
        !self.idle()
    }

    /// Return the bound local address, or `None` before bind/after close.
    pub fn address(&self) -> Result<Option<SocketAddr>> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Ok(None);
        }
        let udp = self
            .inner
            .udp
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        match udp {
            Some(udp) => Ok(Some(udp.local_addr()?)),
            None => Ok(None),
        }
    }

    /// Returns whether two handles refer to the same underlying UDP socket.
    ///
    /// `UdxSocket` is a cheap-clone handle, so cloned handles compare as the
    /// same socket even though they are distinct Rust values.
    pub fn is_same_socket(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Bind the socket to a local address. Returns an error if already bound.
    pub async fn bind(&self, addr: SocketAddr) -> Result<()> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(UdxError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "socket closed",
            )));
        }
        let mut udp = self.inner.udp.lock().unwrap_or_else(|e| e.into_inner());
        if udp.is_some() {
            return Err(UdxError::Io(std::io::Error::other("socket already bound")));
        }
        if self.inner.options.ipv6_only && addr.is_ipv4() {
            return Err(UdxError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "ipv6_only socket cannot bind an IPv4 address",
            )));
        }

        let domain = if addr.is_ipv6() {
            socket2::Domain::IPV6
        } else {
            socket2::Domain::IPV4
        };
        let socket =
            socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
        if addr.is_ipv6() {
            socket.set_only_v6(self.inner.options.ipv6_only)?;
        }
        if self.inner.options.reuse_address {
            socket.set_reuse_address(true)?;
        }
        socket.set_nonblocking(true)?;
        socket.bind(&socket2::SockAddr::from(addr))?;
        let socket = tokio::net::UdpSocket::from_std(socket.into())?;
        *udp = Some(Arc::new(socket));
        Ok(())
    }

    /// Bind to an unspecified local address, preferring IPv6 and falling back
    /// to IPv4 like `udx-native`'s `socket.bind(port)` with no host.
    pub async fn bind_any(&self, port: u16) -> Result<()> {
        match self
            .bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port))
            .await
        {
            Ok(()) => Ok(()),
            Err(error) if !self.inner.options.ipv6_only => self
                .bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port))
                .await
                .map_err(|_| error),
            Err(error) => Err(error),
        }
    }

    /// Return the local address this socket is bound to.
    pub async fn local_addr(&self) -> Result<SocketAddr> {
        let udp = self.inner.udp_arc()?;
        Ok(udp.local_addr()?)
    }

    /// Set the IP time-to-live (IPv4 `IP_TTL` / IPv6 hop limit) used for
    /// outgoing datagrams sent on this socket.
    ///
    /// A low TTL is used by NAT-holepunching probes that intentionally
    /// expire before reaching the remote peer (birthday-attack probes that
    /// must not trigger a "connection refused" ICMP response visible to the
    /// remote NAT), while the default TTL is used for regular traffic.
    pub fn set_ttl(&self, ttl: u32) -> Result<()> {
        let udp = self.inner.udp_arc()?;
        let _guard = self
            .inner
            .send_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(udp.set_ttl(ttl)?)
    }

    /// Return the currently configured IP time-to-live for this socket.
    pub fn ttl(&self) -> Result<u32> {
        let udp = self.inner.udp_arc()?;
        let _guard = self
            .inner
            .send_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(udp.ttl()?)
    }

    /// Return the operating-system UDP receive buffer size.
    pub fn recv_buffer_size(&self) -> Result<usize> {
        let udp = self.inner.udp_arc()?;
        Ok(socket2::SockRef::from(udp.as_ref()).recv_buffer_size()?)
    }

    /// Set the operating-system UDP receive buffer size. The kernel may round
    /// or clamp the requested value; call [`Self::recv_buffer_size`] to read
    /// the effective size.
    pub fn set_recv_buffer_size(&self, size: usize) -> Result<()> {
        let udp = self.inner.udp_arc()?;
        Ok(socket2::SockRef::from(udp.as_ref()).set_recv_buffer_size(size)?)
    }

    /// Return the operating-system UDP send buffer size.
    pub fn send_buffer_size(&self) -> Result<usize> {
        let udp = self.inner.udp_arc()?;
        Ok(socket2::SockRef::from(udp.as_ref()).send_buffer_size()?)
    }

    /// Set the operating-system UDP send buffer size.
    pub fn set_send_buffer_size(&self, size: usize) -> Result<()> {
        let udp = self.inner.udp_arc()?;
        Ok(socket2::SockRef::from(udp.as_ref()).set_send_buffer_size(size)?)
    }

    /// Join an IPv4 multicast group.
    pub fn add_membership_v4(&self, group: Ipv4Addr, interface: Ipv4Addr) -> Result<()> {
        let udp = self.inner.udp_arc()?;
        Ok(udp.join_multicast_v4(group, interface)?)
    }

    /// Leave an IPv4 multicast group.
    pub fn drop_membership_v4(&self, group: Ipv4Addr, interface: Ipv4Addr) -> Result<()> {
        let udp = self.inner.udp_arc()?;
        Ok(udp.leave_multicast_v4(group, interface)?)
    }

    /// Join an IPv6 multicast group using an OS interface index.
    pub fn add_membership_v6(&self, group: Ipv6Addr, interface: u32) -> Result<()> {
        let udp = self.inner.udp_arc()?;
        Ok(udp.join_multicast_v6(&group, interface)?)
    }

    /// Leave an IPv6 multicast group using an OS interface index.
    pub fn drop_membership_v6(&self, group: Ipv6Addr, interface: u32) -> Result<()> {
        let udp = self.inner.udp_arc()?;
        Ok(udp.leave_multicast_v6(&group, interface)?)
    }

    pub(crate) fn sender(&self) -> Result<SocketSender> {
        Ok(SocketSender {
            udp: self.inner.udp_arc()?,
            send_lock: Arc::clone(&self.inner.send_lock),
            counters: Arc::clone(&self.inner.counters),
            runtime: Arc::clone(&self.inner.runtime),
            stream_counters: None,
            socket_id: self.inner.id,
        })
    }

    /// Register a stream to receive packets addressed to `local_id`.
    pub(crate) fn register_stream(
        &self,
        local_id: u32,
        tx: mpsc::Sender<super::stream::IncomingPacket>,
    ) -> Result<()> {
        {
            let mut streams = self.inner.streams.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = streams.get(&local_id) {
                if existing.same_channel(&tx) {
                    drop(streams);
                    self.inner.ensure_recv_loop()?;
                    return Ok(());
                }
                if !existing.is_closed() {
                    return Err(UdxError::Io(std::io::Error::new(
                        std::io::ErrorKind::AddrInUse,
                        format!("UDX stream id {local_id} already registered on socket"),
                    )));
                }
                streams.remove(&local_id);
            }
            streams.insert(local_id, tx);
        }
        self.inner.ensure_recv_loop()?;
        Ok(())
    }

    /// Atomically replace the current demux owner for `local_id`.
    ///
    /// Used only by live route migration when a temporary firewall/listener
    /// stream is handing the same direct socket over to an already-connected
    /// stream. Normal stream creation must use `register_stream`, which keeps
    /// collision detection enabled.
    pub(crate) fn replace_stream(
        &self,
        local_id: u32,
        tx: mpsc::Sender<super::stream::IncomingPacket>,
    ) -> Result<()> {
        self.inner
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(local_id, tx);
        self.inner.ensure_recv_loop()?;
        Ok(())
    }

    pub(crate) fn replace_stream_if_same(
        &self,
        local_id: u32,
        expected: &mpsc::Sender<super::stream::IncomingPacket>,
        tx: mpsc::Sender<super::stream::IncomingPacket>,
    ) -> Result<()> {
        {
            let mut streams = self.inner.streams.lock().unwrap_or_else(|e| e.into_inner());
            let Some(current) = streams.get(&local_id) else {
                return Err(UdxError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("UDX stream id {local_id} handoff owner disappeared"),
                )));
            };
            if !current.same_channel(expected) {
                return Err(UdxError::Io(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("UDX stream id {local_id} handoff owner changed"),
                )));
            }
            streams.insert(local_id, tx);
        }
        self.inner.ensure_recv_loop()?;
        Ok(())
    }

    pub(crate) fn streams_ref(
        &self,
    ) -> Arc<Mutex<HashMap<u32, mpsc::Sender<super::stream::IncomingPacket>>>> {
        Arc::clone(&self.inner.streams)
    }

    /// Watch a local stream ID before a full UDX stream is connected.
    ///
    /// This does not reserve the ID against a real stream. If a stream later
    /// registers `local_id`, stream delivery takes precedence and the watch can
    /// be dropped. Only one live watch may exist for a given ID on a socket.
    pub fn watch_stream(&self, local_id: u32) -> Result<UdxStreamWatch> {
        let (tx, rx) = mpsc::channel(MAX_STREAM_WATCH_BACKLOG);
        let token = self.inner.next_watch_token.fetch_add(1, Ordering::Relaxed);
        {
            let mut watchers = self
                .inner
                .stream_watchers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if watchers
                .get(&local_id)
                .is_some_and(|(_, existing)| !existing.is_closed())
            {
                return Err(UdxError::Io(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    format!("UDX stream id {local_id} already watched on socket"),
                )));
            }
            watchers.insert(local_id, (token, tx));
        }
        self.inner.ensure_recv_loop()?;
        Ok(UdxStreamWatch {
            local_id,
            token,
            watchers: Arc::clone(&self.inner.stream_watchers),
            rx,
        })
    }

    /// Send an unreliable datagram and wait until the operating-system send
    /// syscall accepts it. This is the typed Rust equivalent of
    /// `udx-native` socket `send()`. An unbound socket is automatically bound
    /// to an ephemeral wildcard address first.
    pub async fn send(&self, data: &[u8], addr: SocketAddr, ttl: Option<u32>) -> Result<bool> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Ok(false);
        }
        if !self.bound() {
            self.bind_any(0).await?;
        }
        let sender = self.sender()?;
        let sent = match ttl {
            Some(ttl) => sender.send_to_with_ttl(data, addr, ttl).await?,
            None => sender.send_to(data, addr).await?,
        };
        Ok(sent == data.len())
    }

    /// Send an unreliable datagram to `addr`. Fire-and-forget. This corresponds
    /// to `udx-native` socket `trySend()`, with bounded-queue backpressure
    /// reported as `WouldBlock` instead of silently growing memory.
    pub fn send_to(&self, data: &[u8], addr: SocketAddr) -> Result<()> {
        self.enqueue_unreliable(data, addr, None)
    }

    /// Send an unreliable datagram with a TTL/hop-limit that applies only to
    /// this datagram.
    ///
    /// All sends owned by this `UdxSocket` share a send lock. The TTL is
    /// changed only for the nonblocking send syscall and restored before the
    /// lock is released, so concurrent UDX traffic cannot inherit it.
    pub fn send_to_with_ttl(&self, data: &[u8], addr: SocketAddr, ttl: u32) -> Result<()> {
        self.enqueue_unreliable(data, addr, Some(ttl))
    }

    fn enqueue_unreliable(&self, data: &[u8], addr: SocketAddr, ttl: Option<u32>) -> Result<()> {
        let tx = self.inner.ensure_send_loop()?;
        tx.try_send(OutboundDatagram {
            data: data.to_vec(),
            addr,
            ttl,
        })
        .map_err(|err| {
            let kind = match err {
                mpsc::error::TrySendError::Full(_) => std::io::ErrorKind::WouldBlock,
                mpsc::error::TrySendError::Closed(_) => std::io::ErrorKind::BrokenPipe,
            };
            UdxError::Io(std::io::Error::new(
                kind,
                "unreliable UDP send queue unavailable",
            ))
        })
    }

    /// Begin receiving non-stream datagrams on this socket.
    ///
    /// This legacy receiver is unbounded and should not be used for
    /// network-facing production traffic. Prefer [`Self::recv_start_bounded`].
    #[deprecated(note = "unbounded network queue; use recv_start_bounded")]
    pub fn recv_start(&self) -> Result<mpsc::UnboundedReceiver<Datagram>> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.inner
            .fallback_txs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tx);
        self.inner.ensure_recv_loop()?;
        Ok(rx)
    }

    /// Subscribe to non-UDX datagrams through a bounded lossy queue.
    ///
    /// This is the production path for internal DHT/holepunch consumers. UDP
    /// fallback traffic is inherently lossy, so overload drops the newest
    /// datagram instead of growing memory without bound.
    pub fn recv_start_bounded(&self) -> Result<mpsc::Receiver<Datagram>> {
        let (tx, rx) = mpsc::channel(MAX_FALLBACK_BACKLOG);
        self.inner
            .bounded_fallback_txs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tx);
        self.inner.ensure_recv_loop()?;
        Ok(rx)
    }

    /// Close the socket and stop the receive loop.
    ///
    /// Consumes this handle and closes the shared socket for all clones.
    /// Existing clone handles become unbound and fail subsequent I/O.
    pub async fn close(self) -> Result<()> {
        let inner = Arc::clone(&self.inner);
        drop(self);
        inner.close_impl();
        Ok(())
    }
}
