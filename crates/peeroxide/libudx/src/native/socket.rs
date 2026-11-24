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

/// Revokes already queued actor datagrams on Windows. This fence only narrows
/// ordinary sends; it does not acquire an interface or a routing permission.
#[cfg(windows)]
pub struct UdpActorEpoch(Arc<std::sync::RwLock<bool>>);

#[cfg(windows)]
impl Default for UdpActorEpoch {
    fn default() -> Self {
        Self(Arc::new(std::sync::RwLock::new(true)))
    }
}

#[cfg(windows)]
impl Drop for UdpActorEpoch {
    fn drop(&mut self) {
        *self.0.write().unwrap_or_else(|p| p.into_inner()) = false;
    }
}

#[cfg(windows)]
impl UdpActorEpoch {
    pub fn witness(&self, original: &UdxSocket) -> UdpActorOriginal {
        UdpActorOriginal {
            original: Arc::downgrade(&original.inner),
            epoch: Arc::downgrade(&self.0),
        }
    }

    pub fn sender(&self, original: &UdxSocket) -> UdpActorSender {
        UdpActorSender {
            original: original.clone(),
            epoch: Arc::clone(&self.0),
        }
    }
}

/// Exact creation identity; the witness cannot transmit or prolong the actor.
#[cfg(windows)]
#[derive(Clone)]
pub struct UdpActorOriginal {
    pub(super) original: std::sync::Weak<UdxSocketInner>,
    pub(super) epoch: std::sync::Weak<std::sync::RwLock<bool>>,
}

#[cfg(windows)]
#[derive(Clone)]
pub struct UdpActorSender {
    original: UdxSocket,
    epoch: Arc<std::sync::RwLock<bool>>,
}

#[cfg(windows)]
impl UdpActorSender {
    pub fn enqueue(&self, data: &[u8], destination: SocketAddr, ttl: Option<u32>) -> Result<()> {
        let live = self.epoch.read().unwrap_or_else(|p| p.into_inner());
        if !*live {
            return Err(UdxError::StreamClosed);
        }
        self.original
            .enqueue_actor(data, destination, ttl, Some(self.epoch.clone()))
    }
}

#[cfg(not(windows))]
type PlatformUdpSocket = tokio::net::UdpSocket;
#[cfg(windows)]
pub(super) type PlatformUdpSocket = super::admission::OwnedOriginal<tokio::net::UdpSocket>;
#[cfg(windows)]
impl std::os::windows::io::AsSocket for PlatformUdpSocket {
    fn as_socket(&self) -> std::os::windows::io::BorrowedSocket<'_> {
        std::os::windows::io::AsSocket::as_socket(&**self)
    }
}

struct OutboundDatagram {
    #[cfg(windows)]
    epoch: Option<Arc<std::sync::RwLock<bool>>>,
    #[cfg(windows)]
    ticket: super::admission::Ticket,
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

pub(super) struct UdxSocketInner {
    #[cfg(windows)]
    pub(super) source: OnceLock<Arc<super::admission::Source>>,
    id: u64,
    options: UdxSocketOptions,
    runtime: Arc<RuntimeHandle>,
    counters: Arc<SocketCounters>,
    closed: Arc<AtomicBool>,
    binding: AtomicBool,
    udp: Mutex<Option<Arc<PlatformUdpSocket>>>,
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
            #[cfg(windows)]
            source: OnceLock::new(),
            id: NEXT_SOCKET_ID.fetch_add(1, Ordering::Relaxed),
            options,
            runtime,
            counters: Arc::new(SocketCounters::new()),
            closed: Arc::new(AtomicBool::new(false)),
            binding: AtomicBool::new(false),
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

    fn udp_arc(&self) -> Result<Arc<PlatformUdpSocket>> {
        self.udp
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .cloned()
            .ok_or_else(|| UdxError::Io(std::io::Error::other("socket not bound")))
    }

    #[cfg(windows)]
    pub(super) fn with_open_windows_udp<T>(
        &self,
        f: impl FnOnce(&Arc<PlatformUdpSocket>) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let udp = self.udp.lock().unwrap_or_else(|e| e.into_inner());
        if self.closed.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "original UDX socket is closed",
            ));
        }
        let socket = udp
            .as_ref()
            .ok_or_else(|| std::io::Error::other("original UDX socket is not bound"))?;
        // close_impl uses this same mutex to transition the Windows socket to closed.
        f(socket)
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
            #[cfg(windows)]
            source: self
                .source
                .get()
                .ok_or_else(|| std::io::Error::other("original socket was not declared"))?
                .clone(),
            closed: Arc::clone(&self.closed),
            send_lock: Arc::clone(&self.send_lock),
            counters: Arc::clone(&self.counters),
            runtime: Arc::clone(&self.runtime),
            #[cfg(windows)]
            reliable: None,
            stream_counters: None,
            socket_id: self.id,
        };
        let (tx, mut rx) = mpsc::channel::<OutboundDatagram>(MAX_UNRELIABLE_SEND_BACKLOG);
        let handle = tokio::spawn(async move {
            while let Some(datagram) = rx.recv().await {
                #[cfg(windows)]
                let result = sender
                    .send_ticket(
                        &datagram.data,
                        datagram.addr,
                        datagram.ttl,
                        &datagram.ticket,
                        datagram.epoch.as_deref(),
                    )
                    .await;
                #[cfg(not(windows))]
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
        {
            #[cfg(windows)]
            let _lifecycle = self.udp.lock().unwrap_or_else(|e| e.into_inner());
            let _sending = self.send_lock.lock().unwrap_or_else(|e| e.into_inner());
            self.closed.store(true, Ordering::Release);
            #[cfg(windows)]
            if let Some(source) = self.source.get() {
                let physical = _lifecycle.as_ref().map(|socket| socket.after_drop());
                source.revoke_physical(physical);
            }
        }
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
    #[cfg(windows)]
    source: Arc<super::admission::Source>,
    #[cfg(windows)]
    pub(super) reliable: Option<Arc<super::admission::Reliable>>,
    closed: Arc<AtomicBool>,
    udp: Arc<PlatformUdpSocket>,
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
        #[cfg(unix)]
        {
            // Optional route pre-cap must never create an unprotected socket
            // once coverage is being prepared. Existing packet MTU discovery
            // remains responsible when this optional probe returns None.
            self.runtime
                .underlay
                .with_unprotected_probe(|| link_mtu(addr))
        }
        #[cfg(not(unix))]
        {
            link_mtu(addr)
        }
    }

    #[cfg(windows)]
    pub(super) fn admit_reliable(mut self) -> Result<Self> {
        self.reliable = self.source.reliable()?;
        Ok(self)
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

    // Check after acquiring the send lock on every attempt, including retries.
    fn begin_send(&self) -> std::io::Result<std::sync::MutexGuard<'_, ()>> {
        let guard = self.send_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.closed.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "UDX socket is closed",
            ));
        }
        Ok(guard)
    }

    #[cfg(windows)]
    fn ticket_attempt(
        &self,
        data: &[u8],
        addr: SocketAddr,
        ttl: Option<u32>,
        ticket: &super::admission::Ticket,
        epoch: Option<&std::sync::RwLock<bool>>,
    ) -> std::io::Result<usize> {
        let _sending = self.begin_send()?;
        ticket.syscall_actor(&self.source, self.reliable.as_ref(), epoch, addr, || {
            if let Some(ttl) = ttl {
                let old = self.udp.ttl()?;
                self.udp.set_ttl(ttl)?;
                let result = self.udp.try_send_to(data, addr);
                self.udp.set_ttl(old)?;
                result
            } else {
                self.udp.try_send_to(data, addr)
            }
        })
    }
    #[cfg(windows)]
    async fn send_ticket(
        &self,
        data: &[u8],
        addr: SocketAddr,
        ttl: Option<u32>,
        ticket: &super::admission::Ticket,
        epoch: Option<&std::sync::RwLock<bool>>,
    ) -> std::io::Result<usize> {
        loop {
            let result = {
                let live = epoch.map(|epoch| epoch.read().unwrap_or_else(|p| p.into_inner()));
                if live.as_ref().is_some_and(|guard| !**guard) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "DHT sender retired",
                    ));
                }
                self.ticket_attempt(data, addr, ttl, ticket, epoch)
            };
            match result {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => self.udp.writable().await?,
                Ok(n) => {
                    self.record_send(n);
                    return Ok(n);
                }
                Err(e) => return Err(e),
            }
        }
    }
    #[cfg(windows)]
    pub(crate) fn try_send_to(&self, data: &[u8], addr: SocketAddr) -> std::io::Result<usize> {
        let ticket = self.source.ticket_as(addr, self.reliable.as_ref())?;
        let n = self.ticket_attempt(data, addr, None, &ticket, None)?;
        self.record_send(n);
        Ok(n)
    }
    #[cfg(windows)]
    pub(crate) async fn send_to(&self, data: &[u8], addr: SocketAddr) -> std::io::Result<usize> {
        let ticket = self.source.ticket_as(addr, self.reliable.as_ref())?;
        self.send_ticket(data, addr, None, &ticket, None).await
    }
    #[cfg(windows)]
    async fn send_to_with_ttl(
        &self,
        data: &[u8],
        addr: SocketAddr,
        ttl: u32,
    ) -> std::io::Result<usize> {
        let ticket = self.source.ticket_as(addr, self.reliable.as_ref())?;
        self.send_ticket(data, addr, Some(ttl), &ticket, None).await
    }
    #[cfg(not(windows))]
    pub(crate) fn try_send_to(&self, data: &[u8], addr: SocketAddr) -> std::io::Result<usize> {
        let result = {
            let _guard = self.begin_send()?;
            self.udp.try_send_to(data, addr)
        };
        if let Ok(bytes) = result {
            self.record_send(bytes);
        }
        result
    }

    #[cfg(not(windows))]
    pub(crate) async fn send_to(&self, data: &[u8], addr: SocketAddr) -> std::io::Result<usize> {
        loop {
            let result = {
                let _guard = self.begin_send()?;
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

    #[cfg(not(windows))]
    async fn send_to_with_ttl(
        &self,
        data: &[u8],
        addr: SocketAddr,
        ttl: u32,
    ) -> std::io::Result<usize> {
        loop {
            let result = {
                let _guard = self.begin_send()?;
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

// A cancelled bind leaves the socket unbound and available for a later bind.
struct BindReservation<'a>(&'a AtomicBool);

impl Drop for BindReservation<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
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
        // Only this reservation may publish a socket. It resets even when the
        // async protector is cancelled; no std mutex is held across an await.
        if self.inner.binding.swap(true, Ordering::AcqRel) {
            return Err(UdxError::Io(std::io::Error::other(
                "socket bind in progress",
            )));
        }
        let _reservation = BindReservation(&self.inner.binding);
        if self
            .inner
            .udp
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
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
        #[cfg(windows)]
        let socket = PlatformUdpSocket::new(socket);
        let socket = Arc::new(socket);
        // The runtime registry follows this exact Arc, including SocketSender
        // clones after UdxSocketInner no longer holds it. No receive/send API can
        // reach the descriptor until publication completes.
        #[cfg(unix)]
        let publication = self.inner.runtime.underlay.publish_socket(&socket).await?;
        let publish = |socket: Arc<PlatformUdpSocket>| {
            let mut udp = self.inner.udp.lock().unwrap_or_else(|e| e.into_inner());
            if self.inner.closed.load(Ordering::Acquire) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "socket closed during bind",
                ));
            }
            *udp = Some(socket);
            Ok(())
        };
        #[cfg(unix)]
        publication.commit(|| publish(socket))?;
        #[cfg(windows)]
        self.inner
            .runtime
            .underlay
            .publish_socket(self.inner.id, &self.inner, socket, publish)
            .await?;
        #[cfg(not(any(unix, windows)))]
        publish(socket)?;
        Ok(())
    }

    #[cfg(windows)]
    pub(super) fn declare_destination(&self, peer: Option<SocketAddr>) -> Result<()> {
        let source = self
            .inner
            .runtime
            .underlay
            .admission
            .declare(self.inner.id, peer)?;
        self.inner
            .source
            .set(source)
            .map_err(|_| UdxError::Io(std::io::Error::other("socket already declared")))
    }

    #[cfg(windows)]
    pub(super) fn matches_original(&self, original: &Arc<UdxSocketInner>) -> bool {
        Arc::ptr_eq(&self.inner, original)
    }

    /// Reserve ownership before preparing the original Windows UDP socket.
    #[cfg(windows)]
    #[allow(
        dead_code,
        reason = "Provider activation is gated on full Windows coverage"
    )]
    pub(crate) async fn reserve_windows_unicast(&self) -> Result<super::underlay::UnicastOwner> {
        Ok(self
            .inner
            .runtime
            .underlay
            .reserve_unicast(self.inner.id)
            .await?)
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
        #[cfg(windows)]
        return Ok(self
            .inner
            .source
            .get()
            .ok_or_else(|| std::io::Error::other("missing original declaration"))?
            .membership(group.into(), u32::from(interface), true, || {
                udp.join_multicast_v4(group, interface)
            })?);
        #[cfg(not(windows))]
        Ok(udp.join_multicast_v4(group, interface)?)
    }

    /// Leave an IPv4 multicast group.
    pub fn drop_membership_v4(&self, group: Ipv4Addr, interface: Ipv4Addr) -> Result<()> {
        let udp = self.inner.udp_arc()?;
        #[cfg(windows)]
        return Ok(self
            .inner
            .source
            .get()
            .ok_or_else(|| std::io::Error::other("missing original declaration"))?
            .membership(group.into(), u32::from(interface), false, || {
                udp.leave_multicast_v4(group, interface)
            })?);
        #[cfg(not(windows))]
        Ok(udp.leave_multicast_v4(group, interface)?)
    }

    /// Join an IPv6 multicast group using an OS interface index.
    pub fn add_membership_v6(&self, group: Ipv6Addr, interface: u32) -> Result<()> {
        let udp = self.inner.udp_arc()?;
        #[cfg(windows)]
        return Ok(self
            .inner
            .source
            .get()
            .ok_or_else(|| std::io::Error::other("missing original declaration"))?
            .membership(group.into(), interface, true, || {
                udp.join_multicast_v6(&group, interface)
            })?);
        #[cfg(not(windows))]
        Ok(udp.join_multicast_v6(&group, interface)?)
    }

    /// Leave an IPv6 multicast group using an OS interface index.
    pub fn drop_membership_v6(&self, group: Ipv6Addr, interface: u32) -> Result<()> {
        let udp = self.inner.udp_arc()?;
        #[cfg(windows)]
        return Ok(self
            .inner
            .source
            .get()
            .ok_or_else(|| std::io::Error::other("missing original declaration"))?
            .membership(group.into(), interface, false, || {
                udp.leave_multicast_v6(&group, interface)
            })?);
        #[cfg(not(windows))]
        Ok(udp.leave_multicast_v6(&group, interface)?)
    }

    pub(crate) fn sender(&self) -> Result<SocketSender> {
        Ok(SocketSender {
            udp: self.inner.udp_arc()?,
            #[cfg(windows)]
            source: self
                .inner
                .source
                .get()
                .ok_or_else(|| std::io::Error::other("original socket was not declared"))?
                .clone(),
            closed: Arc::clone(&self.inner.closed),
            send_lock: Arc::clone(&self.inner.send_lock),
            counters: Arc::clone(&self.inner.counters),
            runtime: Arc::clone(&self.inner.runtime),
            #[cfg(windows)]
            reliable: None,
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
        self.enqueue_actor(
            data,
            addr,
            ttl,
            #[cfg(windows)]
            None,
        )
    }

    fn enqueue_actor(
        &self,
        data: &[u8],
        addr: SocketAddr,
        ttl: Option<u32>,
        #[cfg(windows)] epoch: Option<Arc<std::sync::RwLock<bool>>>,
    ) -> Result<()> {
        let tx = self.inner.ensure_send_loop()?;
        #[cfg(windows)]
        let ticket = self
            .inner
            .source
            .get()
            .ok_or_else(|| std::io::Error::other("missing socket declaration"))?
            .ticket_with_actor(addr, None, epoch.as_ref().map(Arc::downgrade))?;
        tx.try_send(OutboundDatagram {
            #[cfg(windows)]
            epoch,
            #[cfg(windows)]
            ticket,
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

#[cfg(all(test, windows))]
mod windows_unicast_tests {
    use super::*;
    use crate::UdxRuntime;
    use libudx_windows_unicast::{Family, get, set};
    use std::{env, os::windows::io::AsSocket};

    async fn assert_original_socket(peer: SocketAddr, bind: SocketAddr, family: Family) {
        let runtime = UdxRuntime::new().unwrap();
        let options = UdxSocketOptions {
            ipv6_only: bind.is_ipv6(),
            ..Default::default()
        };
        let original = runtime.create_bounded_udp(options, peer).unwrap();
        let unrelated = runtime.create_socket_with_options(options).await.unwrap();
        original.bind(bind).await.unwrap();
        unrelated.bind(bind).await.unwrap();
        let retained = original.inner.udp_arc().unwrap();
        let other = unrelated.inner.udp_arc().unwrap();
        let other_setting = get(other.as_socket(), family).unwrap();
        assert_eq!(get(retained.as_socket(), family).unwrap(), 0);
        // The supervisor holds its exact owner before handing the worker a clone.
        let owner = original.reserve_windows_unicast().await.unwrap();
        // An unknown live DHT/socket user on the same runtime precludes mutation.
        assert!(owner.prepare(peer).await.is_err());
        assert_eq!(get(retained.as_socket(), family).unwrap(), 0);
        unrelated.close().await.unwrap();
        let worker_owner = owner.clone();
        let (prepared, completion) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(async move {
            let result = worker_owner.prepare(peer).await;
            let _ = prepared.send(result.is_ok());
            // Simulate a caller losing the result after the kernel mutation.
            std::future::pending::<()>().await;
            result
        });
        assert!(completion.await.unwrap());
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        let installed = get(retained.as_socket(), family).unwrap();
        assert_ne!(installed, 0);
        assert_eq!(get(other.as_socket(), family).unwrap(), other_setting);
        let scoped = runtime.lookup_any("fe80::1%1").await.unwrap_err();
        assert!(matches!(scoped, crate::UdxError::ProtectedDnsUnavailable));
        assert!(runtime.underlay_requires_protection());
        assert!(runtime.lookup_any("::1").await.is_ok());
        assert!(matches!(
            runtime.resolve_underlay("localhost", 0).await,
            Err(crate::UdxError::ProtectedDnsUnavailable)
        ));
        assert!(runtime.create_socket_with_options(options).await.is_err());

        set(retained.as_socket(), family, 0).unwrap();
        assert!(!owner.release().await.unwrap());
        assert!(runtime.create_socket_with_options(options).await.is_err());
        set(retained.as_socket(), family, installed).unwrap();
        assert!(owner.release().await.unwrap());
        let next = original.reserve_windows_unicast().await.unwrap();
        next.prepare(peer).await.unwrap();
        assert!(!owner.release().await.unwrap());
        assert_eq!(get(retained.as_socket(), family).unwrap(), installed);
        original.close().await.unwrap();
        assert!(runtime.create_socket_with_options(options).await.is_err());
        assert!(next.release().await.unwrap());
        assert!(!runtime.underlay_requires_protection());
        assert_eq!(get(retained.as_socket(), family).unwrap(), 0);
        assert_eq!(get(other.as_socket(), family).unwrap(), other_setting);
        runtime
            .create_socket_with_options(options)
            .await
            .unwrap()
            .bind(bind)
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires an operator-provided peer address routed through a physical IPv4 interface"]
    async fn windows_ipv4_unicast_original_socket_and_conditional_release() {
        let peer = env::var("CENTERAL_TEST_WINDOWS_IPV4_PEER")
            .unwrap()
            .parse()
            .unwrap();
        assert_original_socket(peer, "0.0.0.0:0".parse().unwrap(), Family::V4).await;
    }

    #[tokio::test]
    #[ignore = "requires an operator-provided peer address routed through a physical IPv6 interface"]
    async fn windows_ipv6_unicast_original_socket_and_conditional_release() {
        let peer = env::var("CENTERAL_TEST_WINDOWS_IPV6_PEER")
            .unwrap()
            .parse()
            .unwrap();
        assert_original_socket(peer, "[::]:0".parse().unwrap(), Family::V6).await;
    }

    #[tokio::test]
    async fn windows_unsupported_peer_leaves_socket_and_factory_unmodified() {
        let runtime = UdxRuntime::new().unwrap();
        let original = runtime.create_socket().await.unwrap();
        let addr = "0.0.0.0:0".parse().unwrap();
        original.bind(addr).await.unwrap();
        let socket = original.inner.udp_arc().unwrap();
        let previous = get(socket.as_socket(), Family::V4).unwrap();
        drop(original.reserve_windows_unicast().await.unwrap());
        let owner = original.reserve_windows_unicast().await.unwrap();
        assert!(
            owner
                .prepare("239.1.2.3:3030".parse().unwrap())
                .await
                .is_err()
        );
        assert!(owner.release().await.unwrap());
        let error = owner
            .prepare("192.0.2.1:3030".parse().unwrap())
            .await
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(get(socket.as_socket(), Family::V4).unwrap(), previous);
        runtime
            .create_socket()
            .await
            .unwrap()
            .bind(addr)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn windows_closed_original_rejects_prepare_while_raw_socket_is_retained() {
        let runtime = UdxRuntime::new().unwrap();
        let original = runtime.create_socket().await.unwrap();
        let addr = "0.0.0.0:0".parse().unwrap();
        original.bind(addr).await.unwrap();
        let raw = original.inner.udp_arc().unwrap();
        let previous = get(raw.as_socket(), Family::V4).unwrap();
        let owner = original.reserve_windows_unicast().await.unwrap();
        original.clone().close().await.unwrap();
        let peer = "192.0.2.1:3030".parse().unwrap();
        assert_eq!(
            owner.prepare(peer).await.unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        assert!(original.reserve_windows_unicast().await.is_err());
        drop(original);
        assert_eq!(
            owner.prepare(peer).await.unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        assert_eq!(get(raw.as_socket(), Family::V4).unwrap(), previous);
        assert!(owner.release().await.unwrap());
        runtime
            .create_socket()
            .await
            .unwrap()
            .bind(addr)
            .await
            .unwrap();
    }
}

#[cfg(test)]
mod retained_sender_tests {
    use crate::UdxRuntime;

    #[tokio::test]
    async fn retained_sender_rejects_every_send_form_after_logical_close() {
        let runtime = UdxRuntime::new().unwrap();
        let original = runtime.create_socket().await.unwrap();
        original.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let sender = original.sender().unwrap();
        let endpoint = original.local_addr().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), sender.udp.writable())
            .await
            .unwrap()
            .unwrap();
        original.close().await.unwrap();
        let previous_ttl = sender.udp.ttl().unwrap();
        let results = [
            sender.try_send_to(b"closed", endpoint),
            sender.send_to(b"closed", endpoint).await,
            sender.send_to_with_ttl(b"closed", endpoint, 1).await,
        ];
        let packets = runtime.stats().packets_transmitted;
        let ttl = sender.udp.ttl().unwrap();
        eprintln!(
            "post_close results={results:?} packets={packets} ttl={ttl} previous_ttl={previous_ttl}"
        );
        assert_eq!(packets, 0, "kernel accepted a post-close datagram");
        assert_eq!(ttl, previous_ttl);
        for result in results {
            assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
        }
    }
}
