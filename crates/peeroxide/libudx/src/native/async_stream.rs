use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, oneshot};

use super::header::{FLAG_END, Header};
use super::stream::{StreamEvent, StreamInner, StreamRegistration};
use crate::error::Result as UdxResult;

// udx-native framed mode gives up waiting for the rest of a logical frame
// when its application read buffer is nearly full (`< 2 * mtu` free), then
// resumes the same frame with the remaining byte count. Peeroxide's transport
// receive window is 4 MiB, so use the equivalent pressure point here. This is
// important for valid frames larger than one receive window: withholding all
// bytes until the entire frame arrived would otherwise deadlock flow control.
const FRAMED_PRESSURE_LIMIT: usize = 4_194_304 - 2 * 1_200;

/// Cloneable control handle for an active [`UdxAsyncStream`].
///
/// This can force-close a stream even after the async I/O object has been
/// moved to another task, which is useful for connection managers performing
/// duplicate-connection arbitration.
#[derive(Clone)]
pub struct UdxStreamControl {
    inner: Arc<Mutex<StreamInner>>,
    registration: Arc<StreamRegistration>,
}

/// Staged live-route change for an established UDX stream.
///
/// The existing route remains active until [`UdxRouteChange::commit`] is
/// called. Dropping this handle before commit rolls the candidate back and
/// leaves the active route unchanged.
pub struct UdxRouteChange {
    inner: Arc<Mutex<StreamInner>>,
    registration: Arc<StreamRegistration>,
    generation: u64,
    observed_rx: Option<oneshot::Receiver<()>>,
    finished: bool,
}

impl UdxRouteChange {
    /// Send an unreliable empty UDX MESSAGE over the candidate route.
    ///
    /// This probes the candidate without changing reliable sequence state.
    pub async fn probe(&self) -> UdxResult<()> {
        let (udp, remote_addr, remote_id, seq, recv_window, ack) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .candidate_probe(self.generation)?;
        let packet = super::stream::build_message_packet(remote_id, seq, ack, recv_window, &[]);
        udp.send_to(&packet, remote_addr).await?;
        Ok(())
    }

    /// Wait until an unreliable UDX MESSAGE is observed from the candidate
    /// socket/address. The active route is still unchanged when this returns.
    pub async fn confirmed(&mut self) -> UdxResult<()> {
        let Some(rx) = self.observed_rx.take() else {
            return Err(super::super::UdxError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "UDX route confirmation already awaited",
            )));
        };
        rx.await.map_err(|_| super::super::UdxError::StreamClosed)
    }

    /// Atomically make the staged candidate the active route.
    pub fn commit(mut self) -> UdxResult<()> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .commit_route_candidate(self.generation)?;
        self.registration.commit_candidate(self.generation)?;
        self.finished = true;
        Ok(())
    }

    /// Explicitly discard the staged candidate. Dropping the handle has the
    /// same effect.
    pub fn rollback(mut self) {
        self.rollback_inner();
        self.finished = true;
    }

    fn rollback_inner(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rollback_route_candidate(self.generation);
        self.registration.rollback_candidate(self.generation);
    }
}

impl Drop for UdxRouteChange {
    fn drop(&mut self) {
        if !self.finished {
            self.rollback_inner();
        }
    }
}

impl UdxStreamControl {
    pub(crate) fn from_parts(
        inner: Arc<Mutex<StreamInner>>,
        registration: Arc<StreamRegistration>,
    ) -> Self {
        Self {
            inner,
            registration,
        }
    }

    /// Return current UDX transport/congestion statistics.
    pub fn stats(&self) -> super::stream::UdxStreamStats {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        super::stream::stream_stats(&inner)
    }

    /// Current smoothed RTT in milliseconds.
    pub fn rtt(&self) -> u32 {
        self.stats().rtt
    }

    /// Current congestion window in packets.
    pub fn cwnd(&self) -> u32 {
        self.stats().cwnd
    }

    /// Current number of packets in flight.
    pub fn inflight(&self) -> u32 {
        self.stats().inflight
    }

    /// Whether the underlying UDX stream still has an active connection.
    pub fn is_connected(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .connected
    }

    /// Whether the underlying UDX stream has permanently closed.
    ///
    /// Unlike [`Self::is_connected`], a freshly-created or listening stream
    /// is not considered closed. This makes the control suitable for owners
    /// that must retain streams before they establish a remote route.
    pub fn is_closed(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_closed()
    }

    /// Wait until the underlying UDX stream permanently closes.
    ///
    /// Unlike the one-shot receiver owned by the application-facing stream,
    /// this observation is cloneable and does not consume that receiver.
    pub async fn closed(&self) {
        let mut rx = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .close_watch_tx
            .subscribe();
        loop {
            if *rx.borrow_and_update() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    /// Request immediate transport destruction and send a UDX `DESTROY` packet.
    pub fn destroy(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref tx) = guard.notify_tx {
            let _ = tx.send(super::stream::StreamNotify::Destroy);
            return;
        }

        // A freshly-created raw stream may not have started its processor yet.
        // Node's RawStreamSet can still destroy those streams synchronously, so
        // terminate and deregister directly when there is no processor notify
        // channel to carry the request.
        guard.terminate_immediately();
        drop(guard);
        self.registration.unregister_all();
    }

    /// Return the socket currently carrying reliable stream traffic.
    pub fn current_socket(&self) -> Option<super::socket::UdxSocket> {
        self.registration.current_socket()
    }

    /// Return the currently active remote UDP address.
    pub fn current_remote_addr(&self) -> Option<std::net::SocketAddr> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remote_addr
    }

    /// Stage a new remote route while keeping the current route active.
    pub fn begin_remote_change(
        &self,
        socket: &super::socket::UdxSocket,
        remote_id: u32,
        remote_addr: std::net::SocketAddr,
    ) -> UdxResult<UdxRouteChange> {
        self.begin_remote_change_inner(socket, remote_id, remote_addr, None)
    }

    /// Stage a candidate route by consuming the exact temporary listener
    /// handoff capability that currently owns the candidate socket/id.
    pub fn begin_remote_change_with_handoff(
        &self,
        handoff: super::stream::UdxStreamHandoff,
        remote_id: u32,
        remote_addr: std::net::SocketAddr,
    ) -> UdxResult<UdxRouteChange> {
        let socket = handoff.socket.clone();
        self.begin_remote_change_inner(&socket, remote_id, remote_addr, Some(handoff))
    }

    /// Stage a new route while taking over a temporary listener's demux slot.
    ///
    /// This exists for HyperDHT's passive-holepunch handoff. Prefer
    /// [`Self::begin_remote_change`] whenever the candidate socket is not
    /// currently owned by the temporary stream for this same connection.
    #[deprecated(note = "use begin_remote_change_with_handoff for authenticated demux handoff")]
    pub fn begin_remote_change_replacing(
        &self,
        socket: &super::socket::UdxSocket,
        remote_id: u32,
        remote_addr: std::net::SocketAddr,
    ) -> UdxResult<UdxRouteChange> {
        let udp = super::stream::stream_socket_sender(&self.inner, socket)?;
        let (observed_tx, observed_rx) = oneshot::channel();
        let generation = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stage_route_candidate(udp, remote_id, remote_addr, observed_tx)?;
        // Legacy compatibility shim. New code must use a handoff token so a
        // candidate cannot evict an unrelated stream registration.
        if let Err(err) = self
            .registration
            .stage_candidate_legacy_replacing(socket, generation)
        {
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .rollback_route_candidate(generation);
            return Err(err);
        }
        Ok(UdxRouteChange {
            inner: Arc::clone(&self.inner),
            registration: Arc::clone(&self.registration),
            generation,
            observed_rx: Some(observed_rx),
            finished: false,
        })
    }

    fn begin_remote_change_inner(
        &self,
        socket: &super::socket::UdxSocket,
        remote_id: u32,
        remote_addr: std::net::SocketAddr,
        handoff: Option<super::stream::UdxStreamHandoff>,
    ) -> UdxResult<UdxRouteChange> {
        let udp = super::stream::stream_socket_sender(&self.inner, socket)?;
        let (observed_tx, observed_rx) = oneshot::channel();
        let generation = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stage_route_candidate(udp, remote_id, remote_addr, observed_tx)?;
        if let Err(err) = self
            .registration
            .stage_candidate(socket, generation, handoff)
        {
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .rollback_route_candidate(generation);
            return Err(err);
        }
        Ok(UdxRouteChange {
            inner: Arc::clone(&self.inner),
            registration: Arc::clone(&self.registration),
            generation,
            observed_rx: Some(observed_rx),
            finished: false,
        })
    }

    /// Move an established stream to a new UDP socket, remote stream id, and
    /// remote address without resetting its reliability or encryption state.
    ///
    /// The stream remains registered on earlier sockets until it closes so
    /// packets already in flight cannot race deregistration. After this call,
    /// only packets from `remote_addr` are accepted and all queued/retransmit
    /// packets are rewritten for the new remote stream id.
    pub fn change_remote(
        &self,
        socket: &super::socket::UdxSocket,
        remote_id: u32,
        remote_addr: std::net::SocketAddr,
    ) -> UdxResult<()> {
        let udp = super::stream::stream_socket_sender(&self.inner, socket)?;
        self.registration.register(socket)?;
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .migrate_route(udp, remote_id, remote_addr)
    }

    /// Move an established stream to a socket currently occupied by a
    /// temporary listener for the same local stream ID.
    ///
    /// This is the handoff primitive used by relay-to-direct migration: the
    /// listener detects the direct path, then atomically gives its demux slot
    /// to the already-established stream. Callers must only use it when both
    /// registrations represent the same authenticated peer connection.
    #[deprecated(note = "use begin_remote_change_with_handoff and commit after validation")]
    pub fn change_remote_replacing(
        &self,
        socket: &super::socket::UdxSocket,
        remote_id: u32,
        remote_addr: std::net::SocketAddr,
    ) -> UdxResult<()> {
        let udp = super::stream::stream_socket_sender(&self.inner, socket)?;
        self.registration.register_replacing(socket)?;
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .migrate_route(udp, remote_id, remote_addr)
    }

    /// Send an empty reliable DATA packet over the current route and wait for
    /// its acknowledgement.
    ///
    /// Empty DATA packets advance UDX sequence state but are not surfaced to
    /// the application reader. Connection managers use this after
    /// [`Self::change_remote`] to prove that the peer has also reached the new
    /// route before releasing a relay transport.
    pub async fn confirm_remote(&self) -> UdxResult<()> {
        let prep = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.prepare_write(0)?
        };

        super::stream::send_data_packets(
            &self.inner,
            prep.remote_addr,
            prep.remote_id,
            prep.first_seq,
            prep.current_ack,
            prep.recv_window,
            &[],
        )
        .await?;

        prep.ack_rx
            .await
            .map_err(|_| super::super::UdxError::StreamClosed)?
    }

    /// Queue reliable ordered bytes on the active stream without waiting for
    /// their acknowledgement.
    ///
    /// Higher-level writer coordinators use this to submit an entire framed
    /// record atomically with respect to their own serialization lock while
    /// still letting UDX pipeline multiple records in its bounded send queue.
    pub async fn write_ordered(&self, data: &[u8]) -> UdxResult<()> {
        let prep = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.prepare_write(data.len())?
        };
        super::stream::send_data_packets(
            &self.inner,
            prep.remote_addr,
            prep.remote_id,
            prep.first_seq,
            prep.current_ack,
            prep.recv_window,
            data,
        )
        .await
    }

    /// Send an unreliable stream-scoped UDX MESSAGE datagram.
    pub async fn send_message(&self, data: &[u8]) -> UdxResult<()> {
        let (udp, remote_addr, remote_id, seq, recv_window, ack) = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !inner.connected {
                return Err(super::super::UdxError::StreamClosed);
            }
            if data.len() > super::stream::MAX_MESSAGE_BYTES {
                return Err(super::super::UdxError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "UDX message exceeds maximum UDP payload",
                )));
            }
            (
                inner
                    .udp
                    .clone()
                    .ok_or(super::super::UdxError::StreamClosed)?,
                inner
                    .remote_addr
                    .ok_or(super::super::UdxError::StreamClosed)?,
                inner.remote_id,
                inner.next_seq,
                inner.advertised_recv_window(),
                inner.next_remote_seq,
            )
        };
        let packet = super::stream::build_message_packet(remote_id, seq, ack, recv_window, data);
        udp.send_to(&packet, remote_addr).await?;
        Ok(())
    }

    /// Try to send an unreliable UDX MESSAGE without waiting for socket
    /// writability. Returns `WouldBlock` when the UDP socket cannot accept it.
    pub fn try_send_message(&self, data: &[u8]) -> UdxResult<()> {
        let (udp, remote_addr, remote_id, seq, recv_window, ack) = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !inner.connected {
                return Err(super::super::UdxError::StreamClosed);
            }
            if data.len() > super::stream::MAX_MESSAGE_BYTES {
                return Err(super::super::UdxError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "UDX message exceeds maximum UDP payload",
                )));
            }
            (
                inner
                    .udp
                    .clone()
                    .ok_or(super::super::UdxError::StreamClosed)?,
                inner
                    .remote_addr
                    .ok_or(super::super::UdxError::StreamClosed)?,
                inner.remote_id,
                inner.next_seq,
                inner.advertised_recv_window(),
                inner.next_remote_seq,
            )
        };
        let packet = super::stream::build_message_packet(remote_id, seq, ack, recv_window, data);
        udp.try_send_to(&packet, remote_addr)?;
        Ok(())
    }

    /// Bytes written into this UDX stream, excluding empty keepalives.
    pub fn raw_bytes_written(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .raw_bytes_written
    }

    /// Bytes delivered from this UDX stream, excluding empty keepalives.
    pub fn raw_bytes_read(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .raw_bytes_read
    }
}

/// Adapter that implements [`tokio::io::AsyncRead`] and [`tokio::io::AsyncWrite`]
/// over a [`super::stream::UdxStream`].
///
/// Created via [`super::stream::UdxStream::into_async_stream`]. Higher layers
/// (e.g. SecretStream) wrap this for encrypted I/O.
pub struct UdxAsyncStream {
    inner: Arc<Mutex<StreamInner>>,
    registration: Arc<StreamRegistration>,
    read_rx: mpsc::Receiver<StreamEvent>,
    message_rx: mpsc::Receiver<Vec<u8>>,
    read_buf: Vec<u8>,
    read_pos: usize,
    read_eof: bool,
    framed: bool,
    framed_target: Option<usize>,
    framed_buf: Vec<u8>,
    pending_acks: VecDeque<oneshot::Receiver<UdxResult<()>>>,
    processor: Option<tokio::task::JoinHandle<()>>,
    close_rx: Option<oneshot::Receiver<()>>,
    fin_queued: bool,
}

impl UdxAsyncStream {
    pub(crate) fn new(
        inner: Arc<Mutex<StreamInner>>,
        registration: Arc<StreamRegistration>,
        read_rx: mpsc::Receiver<StreamEvent>,
        message_rx: mpsc::Receiver<Vec<u8>>,
        processor: Option<tokio::task::JoinHandle<()>>,
        close_rx: Option<oneshot::Receiver<()>>,
        framed: bool,
    ) -> Self {
        Self {
            inner,
            registration,
            read_rx,
            message_rx,
            read_buf: Vec::new(),
            read_pos: 0,
            read_eof: false,
            framed,
            framed_target: None,
            framed_buf: Vec::new(),
            pending_acks: VecDeque::new(),
            processor,
            close_rx,
            fin_queued: false,
        }
    }

    /// Return current UDX transport/congestion statistics.
    pub fn stats(&self) -> super::stream::UdxStreamStats {
        self.control().stats()
    }

    /// Take the receiver that resolves when the transport closes.
    ///
    /// Returns `None` if the receiver has already been taken.
    pub fn take_close_receiver(&mut self) -> Option<oneshot::Receiver<()>> {
        self.close_rx.take()
    }

    /// Return a cloneable control handle that can force-close this transport.
    pub fn control(&self) -> UdxStreamControl {
        UdxStreamControl {
            inner: Arc::clone(&self.inner),
            registration: Arc::clone(&self.registration),
        }
    }

    /// Receive the next unreliable stream-scoped UDX MESSAGE datagram.
    pub async fn recv_message(&mut self) -> UdxResult<Option<Vec<u8>>> {
        Ok(self.message_rx.recv().await)
    }
}

impl AsyncRead for UdxAsyncStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.read_eof {
            return Poll::Ready(Ok(()));
        }

        if self.read_pos < self.read_buf.len() {
            let remaining = &self.read_buf[self.read_pos..];
            let n = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..n]);
            self.read_pos += n;
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .app_consumed(n);
            if self.read_pos >= self.read_buf.len() {
                self.read_buf.clear();
                self.read_pos = 0;
            }
            return Poll::Ready(Ok(()));
        }

        loop {
            match self.read_rx.poll_recv(cx) {
                Poll::Ready(Some(StreamEvent::Data(data))) => {
                    let data = if self.framed {
                        if self.framed_target.is_none() && self.framed_buf.is_empty() {
                            // udx-native permanently falls back to interactive
                            // mode when the first read callback for a frame is
                            // too short to contain the three-byte frame prefix.
                            if data.len() < 3 {
                                self.framed = false;
                                data
                            } else {
                                let target = 3usize
                                    + usize::from(data[0])
                                    + (usize::from(data[1]) << 8)
                                    + (usize::from(data[2]) << 16);
                                if data.len() > target {
                                    self.framed = false;
                                    data
                                } else if data.len() == target {
                                    data
                                } else {
                                    self.framed_target = Some(target);
                                    self.framed_buf = data;
                                    continue;
                                }
                            }
                        } else {
                            self.framed_buf.extend_from_slice(&data);
                            let target = self.framed_target.unwrap_or(0);
                            if self.framed_buf.len() < target {
                                if self.framed_buf.len() < FRAMED_PRESSURE_LIMIT {
                                    continue;
                                }
                                let data = std::mem::take(&mut self.framed_buf);
                                self.framed_target = Some(target - data.len());
                                data
                            } else {
                                let accumulated = std::mem::take(&mut self.framed_buf);
                                self.framed_target = None;
                                if accumulated.len() > target {
                                    self.framed = false;
                                }
                                accumulated
                            }
                        }
                    } else {
                        data
                    };

                    let n = data.len().min(buf.remaining());
                    buf.put_slice(&data[..n]);
                    self.inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .app_consumed(n);
                    if n < data.len() {
                        self.read_buf = data;
                        self.read_pos = n;
                    }
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(StreamEvent::End)) | Poll::Ready(None) => {
                    // If a malformed/incomplete framed record reaches EOF,
                    // udx-native cannot wait for more bytes either. Surface
                    // the bytes already accepted before reporting EOF.
                    if !self.framed_buf.is_empty() {
                        self.framed = false;
                        self.framed_target = None;
                        let data = std::mem::take(&mut self.framed_buf);
                        let n = data.len().min(buf.remaining());
                        buf.put_slice(&data[..n]);
                        self.inner
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .app_consumed(n);
                        if n < data.len() {
                            self.read_buf = data;
                            self.read_pos = n;
                        } else {
                            self.read_eof = true;
                        }
                        return Poll::Ready(Ok(()));
                    }
                    self.read_eof = true;
                    return Poll::Ready(Ok(()));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl AsyncWrite for UdxAsyncStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        while let Some(front) = self.pending_acks.front_mut() {
            match Pin::new(front).poll(cx) {
                Poll::Ready(Ok(Ok(()))) => {
                    self.pending_acks.pop_front();
                }
                Poll::Ready(Ok(Err(e))) => {
                    self.pending_acks.pop_front();
                    return Poll::Ready(Err(io::Error::other(e.to_string())));
                }
                Poll::Ready(Err(_)) => {
                    self.pending_acks.pop_front();
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "UDX stream closed",
                    )));
                }
                Poll::Pending => break,
            }
        }

        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }

        let (accepted, prep, max_payload) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let accepted = buf.len().min(inner.write_capacity_payload());
            if accepted == 0 {
                inner.register_write_waker(cx.waker());
                return Poll::Pending;
            }
            let p = inner
                .prepare_write(accepted)
                .map_err(|e| io::Error::other(e.to_string()))?;
            let mp = inner.max_payload();
            (accepted, p, mp)
        };

        let data = &buf[..accepted];
        let remote_addr = prep.remote_addr;
        let remote_id = prep.remote_id;
        let first_seq = prep.first_seq;
        let current_ack = prep.current_ack;
        let recv_window = prep.recv_window;

        let chunk_count = accepted.div_ceil(max_payload);
        let mut packets = Vec::with_capacity(chunk_count);
        for (i, chunk) in data.chunks(max_payload).enumerate() {
            let seq = first_seq.wrapping_add(i as u32);
            let packet = super::stream::build_data_packet_with_window(
                remote_id,
                seq,
                current_ack,
                recv_window,
                chunk,
            );
            packets.push((seq, packet));
        }

        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.send_idle() {
                guard
                    .congestion
                    .on_transmit_start(std::time::Instant::now());
            }
            guard.queue_for_send(packets, remote_addr);
        }

        self.pending_acks.push_back(prep.ack_rx);
        Poll::Ready(Ok(accepted))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            let Some(front) = self.pending_acks.front_mut() else {
                return Poll::Ready(Ok(()));
            };
            match Pin::new(front).poll(cx) {
                Poll::Ready(Ok(Ok(()))) => {
                    self.pending_acks.pop_front();
                }
                Poll::Ready(Ok(Err(e))) => {
                    self.pending_acks.pop_front();
                    return Poll::Ready(Err(io::Error::other(e.to_string())));
                }
                Poll::Ready(Err(_)) => {
                    self.pending_acks.pop_front();
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "UDX stream closed",
                    )));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.as_mut().poll_flush(cx) {
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            Poll::Pending => return Poll::Pending,
        }

        if self.fin_queued {
            return Poll::Ready(Ok(()));
        }

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.connected {
            return Poll::Ready(Ok(()));
        }
        let remote_addr = inner.remote_addr;
        if let Some(addr) = remote_addr {
            let remote_id = inner.remote_id;
            let seq = inner.next_seq;
            inner.next_seq = seq.wrapping_add(1);
            let ack = inner.next_remote_seq;

            let header = Header {
                type_flags: FLAG_END,
                data_offset: 0,
                remote_id,
                recv_window: inner.advertised_recv_window(),
                seq,
                ack,
            };
            let packet = header.encode().to_vec();

            let (ack_tx, ack_rx) = oneshot::channel();
            inner.pending_writes.push(super::stream::PendingWrite {
                ack_threshold: seq.wrapping_add(1),
                tx: Some(ack_tx),
            });

            inner.queue_for_send(vec![(seq, packet)], addr);
            drop(inner);

            self.fin_queued = true;
            self.pending_acks.push_back(ack_rx);
            return self.as_mut().poll_shutdown(cx);
        }
        Poll::Ready(Ok(()))
    }
}

impl Unpin for UdxAsyncStream {}

impl Drop for UdxAsyncStream {
    fn drop(&mut self) {
        // Accepted writes remain owned by the processor until ACKed or until
        // the normal retransmission failure path closes the stream.
        let _ = self.processor.take();
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref tx) = guard.notify_tx {
            let _ = tx.send(super::stream::StreamNotify::DropAfterDrain);
        }
    }
}
