//! Shared UDP socket pool used by NAT hole-punching.
//!
//! `SocketPool` hands out `SocketRef` references to ephemeral UDP
//! sockets bound on local ports, multiplexing receive of incoming
//! `PEER_HOLEPUNCH` probes through a dedicated channel (`HolepunchEvent`).
//! The [`crate::holepuncher::Holepuncher`] uses this pool to launch the
//! birthday-attack probe sequence required to traverse symmetric NATs.
//!
//! Most consumers use the pool indirectly via
//! [`crate::hyperdht::HyperDhtHandle::connect`]; direct use is only needed
//! for custom DHT-server orchestration or low-level hole-punch experiments.

#![allow(missing_docs)]

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use libudx::{Datagram, UdxRuntime, UdxSocket};
use tokio::sync::mpsc;

const HOLEPUNCH_MSG: &[u8] = &[0];
const HOLEPUNCH_TTL: u32 = 5;
const DEFAULT_TTL: u32 = 64;
const INTERNAL_HOLEPUNCH_BACKLOG: usize = 256;
const INTERNAL_DHT_REPLY_BACKLOG: usize = 256;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SocketPoolError {
    #[error("udx error: {0}")]
    Udx(#[from] libudx::UdxError),
    #[error("invalid address: {0}")]
    AddrParse(#[from] std::net::AddrParseError),
}

pub type Result<T> = std::result::Result<T, SocketPoolError>;

fn socket_addr(host: &str, port: u16) -> Result<SocketAddr> {
    Ok(SocketAddr::new(host.parse::<IpAddr>()?, port))
}

#[derive(Debug, Default)]
pub(crate) struct SocketPoolStatsCounters {
    sockets_added: AtomicU64,
    sockets_removed: AtomicU64,
}

impl SocketPoolStatsCounters {
    pub(crate) fn snapshot(&self) -> (u64, u64) {
        (
            self.sockets_added.load(Ordering::Relaxed),
            self.sockets_removed.load(Ordering::Relaxed),
        )
    }
}

pub struct SocketPool {
    host: String,
    stats: Arc<SocketPoolStatsCounters>,
}

impl SocketPool {
    pub fn new(host: String) -> Self {
        Self::with_stats(host, Arc::new(SocketPoolStatsCounters::default()))
    }

    pub(crate) fn with_stats(host: String, stats: Arc<SocketPoolStatsCounters>) -> Self {
        Self { host, stats }
    }

    pub async fn acquire(&self, runtime: &UdxRuntime) -> Result<SocketRef> {
        self.acquire_impl(runtime, false).await
    }

    pub(crate) async fn acquire_internal(&self, runtime: &UdxRuntime) -> Result<SocketRef> {
        self.acquire_impl(runtime, true).await
    }

    async fn acquire_impl(
        &self,
        runtime: &UdxRuntime,
        bounded_internal: bool,
    ) -> Result<SocketRef> {
        let socket = runtime.create_socket().await?;
        let addr = socket_addr(&self.host, 0)?;
        socket.bind(addr).await?;

        let recv_rx = socket.recv_start_bounded()?;
        if bounded_internal {
            let (hp_tx, hp_rx) = mpsc::channel(INTERNAL_HOLEPUNCH_BACKLOG);
            let (dht_tx, dht_rx) = mpsc::channel(INTERNAL_DHT_REPLY_BACKLOG);
            let recv_task = tokio::spawn(route_messages_bounded(recv_rx, hp_tx, dht_tx));
            self.stats.sockets_added.fetch_add(1, Ordering::Relaxed);
            Ok(SocketRef {
                socket,
                stats: Arc::clone(&self.stats),
                holepunch_rx: None,
                dht_reply_rx: None,
                bounded_holepunch_rx: Some(hp_rx),
                bounded_dht_reply_rx: Some(dht_rx),
                _recv_task: Some(recv_task),
            })
        } else {
            let (hp_tx, hp_rx) = mpsc::unbounded_channel();
            let (dht_tx, dht_rx) = mpsc::unbounded_channel();
            let recv_task = tokio::spawn(route_messages(recv_rx, hp_tx, dht_tx));
            self.stats.sockets_added.fetch_add(1, Ordering::Relaxed);
            Ok(SocketRef {
                socket,
                stats: Arc::clone(&self.stats),
                holepunch_rx: Some(hp_rx),
                dht_reply_rx: Some(dht_rx),
                bounded_holepunch_rx: None,
                bounded_dht_reply_rx: None,
                _recv_task: Some(recv_task),
            })
        }
    }
}

async fn route_messages_bounded(
    mut recv_rx: mpsc::Receiver<Datagram>,
    hp_tx: mpsc::Sender<HolepunchEvent>,
    dht_tx: mpsc::Sender<Datagram>,
) {
    while let Some(dgram) = recv_rx.recv().await {
        match classify_inbound(&dgram.data) {
            InboundClass::Holepunch => {
                let _ = hp_tx.try_send(HolepunchEvent { addr: dgram.addr });
            }
            InboundClass::DhtResponse => {
                let _ = dht_tx.try_send(dgram);
            }
            InboundClass::UdxFrame | InboundClass::Drop => {}
        }
    }
}

async fn route_messages(
    mut recv_rx: mpsc::Receiver<Datagram>,
    hp_tx: mpsc::UnboundedSender<HolepunchEvent>,
    dht_tx: mpsc::UnboundedSender<Datagram>,
) {
    while let Some(dgram) = recv_rx.recv().await {
        match classify_inbound(&dgram.data) {
            InboundClass::Holepunch => {
                tracing::debug!(addr = %dgram.addr, len = dgram.data.len(), "socket_pool: holepunch probe received");
                let _ = hp_tx.send(HolepunchEvent { addr: dgram.addr });
            }
            InboundClass::DhtResponse => {
                tracing::trace!(addr = %dgram.addr, len = dgram.data.len(), "socket_pool: DHT response forwarded");
                let _ = dht_tx.send(dgram);
            }
            InboundClass::UdxFrame | InboundClass::Drop => {
                // UDX frames are handled by libudx's own demux before fallback
                // datagrams reach this lane; DHT requests are not expected on
                // a holepunch socket; both are silently dropped.
            }
        }
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub struct HolepunchEvent {
    pub addr: SocketAddr,
}

pub struct SocketRef {
    pub socket: UdxSocket,
    stats: Arc<SocketPoolStatsCounters>,
    pub holepunch_rx: Option<mpsc::UnboundedReceiver<HolepunchEvent>>,
    pub dht_reply_rx: Option<mpsc::UnboundedReceiver<Datagram>>,
    bounded_holepunch_rx: Option<mpsc::Receiver<HolepunchEvent>>,
    bounded_dht_reply_rx: Option<mpsc::Receiver<Datagram>>,
    _recv_task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for SocketRef {
    fn drop(&mut self) {
        if let Some(task) = self._recv_task.take() {
            task.abort();
        }
        self.stats.sockets_removed.fetch_add(1, Ordering::Relaxed);
    }
}

impl SocketRef {
    /// The holepunch receiver is `Some(...)` immediately after `SocketPool::acquire()`.
    /// The Holepuncher recv-adapter takes ownership through this accessor exactly once;
    /// subsequent calls return `None`.
    pub fn take_holepunch_rx(&mut self) -> Option<mpsc::UnboundedReceiver<HolepunchEvent>> {
        self.holepunch_rx.take()
    }

    /// Take ownership of the DHT-reply receiver. Datagrams whose payload
    /// `messages::decode_message` parses as a `Message::Response` are
    /// forwarded here. Used by `Nat::auto_sample` to receive PING-via-socket
    /// replies through the puncher socket's own NAT mapping.
    pub fn take_dht_reply_rx(&mut self) -> Option<mpsc::UnboundedReceiver<Datagram>> {
        self.dht_reply_rx.take()
    }

    pub(crate) fn take_holepunch_rx_bounded(&mut self) -> Option<mpsc::Receiver<HolepunchEvent>> {
        self.bounded_holepunch_rx.take()
    }

    pub(crate) fn take_dht_reply_rx_bounded(&mut self) -> Option<mpsc::Receiver<Datagram>> {
        self.bounded_dht_reply_rx.take()
    }

    pub fn send_holepunch(&self, addr: SocketAddr, low_ttl: bool) -> Result<()> {
        let ttl = if low_ttl { HOLEPUNCH_TTL } else { DEFAULT_TTL };
        self.socket.send_to_with_ttl(HOLEPUNCH_MSG, addr, ttl)?;
        Ok(())
    }

    pub fn send_holepunch_to(&self, host: &str, port: u16, low_ttl: bool) -> Result<()> {
        let addr = socket_addr(host, port)?;
        self.send_holepunch(addr, low_ttl)
    }
}

pub fn random_port() -> u16 {
    1000 + (rand::random::<f64>() * 64536.0) as u16
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InboundClass {
    Holepunch,
    UdxFrame,
    DhtResponse,
    Drop,
}

/// Classify an inbound datagram on a holepunch socket. UDX frames are
/// libudx's responsibility (demuxed before they reach this lane) so they
/// are dropped defensively; `decode_message` parses the rest, forwarding
/// only well-formed `Message::Response` datagrams.
pub(crate) fn classify_inbound(buf: &[u8]) -> InboundClass {
    if buf.len() <= 1 {
        return InboundClass::Holepunch;
    }
    if buf.len() >= 20 && buf[0] == 0xFF {
        return InboundClass::UdxFrame;
    }
    match crate::messages::decode_message(buf) {
        Ok(crate::messages::Message::Response(_)) => InboundClass::DhtResponse,
        _ => InboundClass::Drop,
    }
}

/// Map a raw `firewall` value into the punch-strategy bucket the Holepuncher
/// dispatcher understands.
///
/// Matches Node `hyperdht/lib/holepuncher.js:333-335`: only `OPEN →
/// CONSISTENT`. `UNKNOWN` no longer gets silently coerced — by the time
/// `punch()` runs the puncher's `Nat` has been seeded by
/// [`crate::holepuncher::Holepuncher::auto_sample`] which settles the
/// firewall to `CONSISTENT` / `RANDOM` via real reflexive samples.
pub fn coerce_firewall(fw: u64) -> u64 {
    use crate::hyperdht_messages::{FIREWALL_CONSISTENT, FIREWALL_OPEN};
    if fw == FIREWALL_OPEN {
        FIREWALL_CONSISTENT
    } else {
        fw
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hyperdht_messages::{
        FIREWALL_CONSISTENT, FIREWALL_OPEN, FIREWALL_RANDOM, FIREWALL_UNKNOWN,
    };

    #[test]
    fn random_port_in_range() {
        for _ in 0..1000 {
            let p = random_port();
            assert!(p >= 1000);
        }
    }

    #[test]
    fn socket_addr_supports_ipv4_and_ipv6_literals() {
        assert_eq!(
            socket_addr("127.0.0.1", 1234).unwrap(),
            "127.0.0.1:1234".parse().unwrap()
        );
        assert_eq!(
            socket_addr("::1", 1234).unwrap(),
            "[::1]:1234".parse().unwrap()
        );
        assert_eq!(socket_addr("::", 0).unwrap(), "[::]:0".parse().unwrap());
    }

    #[test]
    fn coerce_open_to_consistent() {
        assert_eq!(coerce_firewall(FIREWALL_OPEN), FIREWALL_CONSISTENT);
    }

    #[test]
    fn coerce_consistent_unchanged() {
        assert_eq!(coerce_firewall(FIREWALL_CONSISTENT), FIREWALL_CONSISTENT);
    }

    #[test]
    fn coerce_random_unchanged() {
        assert_eq!(coerce_firewall(FIREWALL_RANDOM), FIREWALL_RANDOM);
    }

    #[test]
    fn coerce_unknown_unchanged() {
        assert_eq!(coerce_firewall(FIREWALL_UNKNOWN), FIREWALL_UNKNOWN);
    }

    #[tokio::test]
    async fn socket_pool_stats_count_add_and_remove_once() {
        let runtime = UdxRuntime::new().expect("runtime");
        let stats = Arc::new(SocketPoolStatsCounters::default());
        let pool = SocketPool::with_stats("127.0.0.1".into(), Arc::clone(&stats));

        let socket = pool.acquire(&runtime).await.expect("acquire");
        assert_eq!(stats.snapshot(), (1, 0));
        drop(socket);
        assert_eq!(stats.snapshot(), (1, 1));
    }

    #[test]
    fn demux_routes_one_byte_to_holepunch() {
        let buf = [0u8; 1];
        assert_eq!(classify_inbound(&buf), InboundClass::Holepunch);
    }

    #[test]
    fn demux_drops_udx_framed_packet() {
        let mut buf = vec![0u8; 25];
        buf[0] = 0xFF;
        assert_eq!(
            classify_inbound(&buf),
            InboundClass::UdxFrame,
            "25-byte 0xFF-prefix packet must classify as UdxFrame (stub returns Drop — RED)",
        );
    }

    #[test]
    fn demux_routes_dht_response_to_reply_lane() {
        use crate::messages::{Ipv4Peer, Response, encode_response_to_bytes};
        let resp = Response {
            tid: 1,
            to: Ipv4Peer {
                host: "127.0.0.1".into(),
                port: 9000,
            },
            id: None,
            token: None,
            closer_nodes: vec![],
            error: 0,
            value: None,
        };
        let buf = encode_response_to_bytes(&resp).unwrap();
        assert_eq!(
            classify_inbound(&buf),
            InboundClass::DhtResponse,
            "valid DHT Response bytes must classify as DhtResponse (stub returns Drop — RED)",
        );
    }
}
