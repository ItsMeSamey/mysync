use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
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

/// Opaque identity of one active route within one UDX stream.
///
/// The endpoint alone does not identify a route: migration may replace its
/// socket or return to a previously used endpoint. Snapshots retain only a weak
/// stream identity, and do not keep a connection or socket alive.
#[derive(Clone)]
pub struct UdxRouteSnapshot {
    stream: Weak<Mutex<StreamInner>>,
    revision: u64,
    socket_id: u64,
    remote_id: u32,
    remote_addr: std::net::SocketAddr,
}

impl UdxRouteSnapshot {
    /// Revision within this stream, not a global or persistent identifier.
    pub fn revision(&self) -> u64 {
        self.revision
    }
    /// Remote UDP endpoint at the observation instant.
    pub fn remote_addr(&self) -> std::net::SocketAddr {
        self.remote_addr
    }
    /// Match the same stream, local socket, remote tuple and UDX peer id even
    /// after returning to the original relay. This does not authorize a commit;
    /// stage and commit each require the exact current revision.
    pub fn same_transport_path(&self, other: &Self) -> bool {
        self.stream.ptr_eq(&other.stream)
            && self.socket_id == other.socket_id
            && self.remote_id == other.remote_id
            && self.remote_addr == other.remote_addr
    }
    /// Whether both observations refer to the exact same stream route.
    pub fn same_route(&self, other: &Self) -> bool {
        self.stream.ptr_eq(&other.stream)
            && self.revision == other.revision
            && self.remote_addr == other.remote_addr
    }
}

impl std::fmt::Debug for UdxRouteSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UdxRouteSnapshot")
            .field("revision", &self.revision)
            .field("remote_addr", &self.remote_addr)
            .finish_non_exhaustive()
    }
}

fn snapshot_route(
    inner: &Arc<Mutex<StreamInner>>,
    state: &StreamInner,
) -> Option<UdxRouteSnapshot> {
    if !state.connected || state.is_closed() {
        return None;
    }
    Some(UdxRouteSnapshot {
        stream: Arc::downgrade(inner),
        revision: state.route_revision?,
        socket_id: state.udp.as_ref()?.socket_id,
        remote_id: state.remote_id,
        remote_addr: state.remote_addr?,
    })
}

#[cfg(windows)]
#[derive(Clone)]
pub(super) struct ReliableProof {
    expected: UdxRouteSnapshot,
    registration: Weak<StreamRegistration>,
}
#[cfg(windows)]
impl ReliableProof {
    pub(super) fn with_current<T>(
        &self,
        original: &Arc<super::socket::UdxSocketInner>,
        peer: std::net::SocketAddr,
        act: impl FnOnce(&Arc<super::admission::Reliable>) -> io::Result<T>,
    ) -> io::Result<T> {
        let stale = || io::Error::other("original reliable route changed");
        let stream = self.expected.stream.upgrade().ok_or_else(stale)?;
        let registration = self.registration.upgrade().ok_or_else(stale)?;
        let state = stream.lock().map_err(|_| stale())?;
        let now = snapshot_route(&stream, &state).ok_or_else(stale)?;
        if !now.same_route(&self.expected)
            || !now.same_transport_path(&self.expected)
            || now.remote_addr() != peer
            || state.candidate_route.is_some()
        {
            return Err(stale());
        }
        let producer = state
            .udp
            .as_ref()
            .and_then(|s| s.reliable.as_ref())
            .ok_or_else(stale)?;
        registration.with_exclusive_original(original, producer, || act(producer))
    }
}
fn require_current_route(
    inner: &Arc<Mutex<StreamInner>>,
    state: &StreamInner,
    expected: &UdxRouteSnapshot,
) -> UdxResult<()> {
    if !snapshot_route(inner, state).is_some_and(|current| current.same_route(expected)) {
        return Err(io::Error::new(io::ErrorKind::NotFound, "stream route has changed").into());
    }
    Ok(())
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
    /// Check this stage's current stream, relay revision, and exact socket registration.
    /// The result is an observation; stage ownership may change after the call.
    pub fn is_current_for(&self, expected: &UdxRouteSnapshot) -> bool {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        snapshot_route(&self.inner, &state).is_some_and(|current| current.same_route(expected))
            && state
                .candidate_route
                .as_ref()
                .is_some_and(|route| route.generation == self.generation)
            && self.registration.owns_candidate(self.generation)
    }

    /// Reserve the negotiated candidate-only nonce envelope on this stream.
    /// An incoming token is released only for this staged tuple and receive cookie.
    pub fn arm_candidate_nonce(
        &self,
        expected: &UdxRouteSnapshot,
        cookie: [u8; 16],
    ) -> UdxResult<oneshot::Receiver<[u8; 32]>> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        require_current_route(&self.inner, &state, expected)?;
        if !self.registration.owns_candidate(self.generation) {
            return Err(io::Error::other("candidate registration changed").into());
        }
        state.arm_nonce(self.generation, cookie)
    }

    /// Send one candidate-only return-routability challenge on a negotiated stage.
    pub async fn send_candidate_nonce(
        &self,
        expected: &UdxRouteSnapshot,
        cookie: [u8; 16],
        secret: [u8; 32],
    ) -> UdxResult<()> {
        let (udp, addr, id, seq, window, ack) = {
            let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            require_current_route(&self.inner, &state, expected)?;
            if !self.registration.owns_candidate(self.generation)
                || !state.nonce_armed(self.generation)
            {
                return Err(io::Error::other("candidate proof stage changed").into());
            }
            state.candidate_probe(self.generation)?
        };
        let message = super::stream::nonce_message(cookie, secret);
        let packet = super::stream::build_message_packet(id, seq, ack, window, &message);
        udp.send_to(&packet, addr).await?;
        Ok(())
    }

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
    /// socket/address. If that tuple is also the active route, only a header-only
    /// MESSAGE qualifies. An empty application MESSAGE has the same wire form
    /// as [`Self::probe`]. Nonempty application messages continue to the receiver.
    /// The active route is still unchanged when this returns.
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
    pub fn commit(self) -> UdxResult<()> {
        self.commit_observed().map(|_| ())
    }

    /// Commit and return the exact route revision installed by this operation.
    ///
    /// `None` means observation revisions were exhausted; migration still
    /// succeeded. The token does not assert that the route remains current.
    pub fn commit_observed(mut self) -> UdxResult<Option<UdxRouteSnapshot>> {
        let snapshot = {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            self.registration.commit_candidate(self.generation, || {
                state.commit_route_candidate(self.generation)
            })?;
            snapshot_route(&self.inner, &state)
        };
        self.finished = true;
        Ok(snapshot)
    }

    /// Promote an owner-authorized candidate and retain the prior socket registration
    /// until restoration or stream closure. Only the active tuple accepts traffic.
    /// Endpoint authentication and ownership of any relay task stay with the caller.
    pub fn commit_retaining_prior(
        self,
        expected: &UdxRouteSnapshot,
    ) -> UdxResult<UdxRouteSnapshot> {
        self.commit_with_prior(expected, false)
    }

    /// Promote a bilaterally authorized route, keeping the old receive path
    /// and permitting one fallback for unacknowledged reliable work.
    pub fn commit_with_standby_recovery(
        self,
        expected: &UdxRouteSnapshot,
    ) -> UdxResult<UdxRouteSnapshot> {
        self.commit_with_prior(expected, true)
    }

    fn commit_with_prior(
        mut self,
        expected: &UdxRouteSnapshot,
        recover: bool,
    ) -> UdxResult<UdxRouteSnapshot> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        require_current_route(&self.inner, &state, expected)?;
        if expected.revision == u64::MAX {
            return Err(io::Error::other("route revision exhausted").into());
        }
        let sender = state.udp.clone().ok_or(crate::UdxError::StreamClosed)?;
        let prior = (sender, state.remote_id, expected.remote_addr, recover);
        self.registration
            .commit_candidate_with_prior(self.generation, Some(prior), || {
                state.commit_route_candidate(self.generation)
            })?;
        self.finished = true;
        Ok(snapshot_route(&self.inner, &state).expect("validated successor revision"))
    }

    /// Explicitly discard the staged candidate. Dropping the handle has the
    /// same effect.
    pub fn rollback(mut self) {
        self.rollback_inner();
        self.finished = true;
    }

    fn rollback_inner(&self) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.rollback_route_candidate(self.generation);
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

    /// Return the registered socket only if it matches this exact stream route.
    ///
    /// Registration and stream state are sampled separately, so a concurrent
    /// route change can make this return `None`. The handle is a point-in-time
    /// observation, not a route pin; callers must recheck after further reads.
    pub fn socket_for_route(&self, route: &UdxRouteSnapshot) -> Option<super::socket::UdxSocket> {
        let socket = self.registration.current_socket()?;
        let socket_id = socket.sender().ok()?.socket_id;
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let current = snapshot_route(&self.inner, &state)?;
        (current.same_route(route) && state.udp.as_ref()?.socket_id == socket_id).then_some(socket)
    }

    /// Captures cleanup authority before prepare. Prepare rechecks the physical stream,
    /// exact revision and demux slot, holding them through interface mutation.
    #[cfg(windows)]
    pub async fn reserve_original_reliable(
        &self,
        expected: &UdxRouteSnapshot,
        upstream: Weak<std::sync::atomic::AtomicBool>,
    ) -> UdxResult<super::underlay::ReliableUdpReservation> {
        let socket = self
            .socket_for_route(expected)
            .ok_or_else(|| io::Error::other("original reliable route changed"))?;
        let mut owner = socket.reserve_windows_unicast().await?;
        owner.upstream = Some(upstream);
        owner.reliable = Some(ReliableProof {
            expected: expected.clone(),
            registration: Arc::downgrade(&self.registration),
        });
        Ok(super::underlay::ReliableUdpReservation {
            owner,
            peer: expected.remote_addr(),
        })
    }
    /// Return the currently active remote UDP address.
    pub fn current_remote_addr(&self) -> Option<std::net::SocketAddr> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remote_addr
    }

    /// Observe the active route under the stream lock. Closed, not-yet-connected,
    /// or revision-exhausted streams return `None`.
    pub fn route_snapshot(&self) -> Option<UdxRouteSnapshot> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        snapshot_route(&self.inner, &state)
    }

    /// Restore the retained socket and retarget queued and unacknowledged writes.
    /// The expected snapshot must identify the same stream and its active revision.
    pub fn restore_retained_prior(&self, expected: &UdxRouteSnapshot) -> UdxResult<()> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        require_current_route(&self.inner, &state, expected)?;
        self.registration.restore_prior(&mut state)
    }

    /// Stage a new remote route while keeping the current route active.
    pub fn begin_remote_change(
        &self,
        socket: &super::socket::UdxSocket,
        remote_id: u32,
        remote_addr: std::net::SocketAddr,
    ) -> UdxResult<UdxRouteChange> {
        self.begin_remote_change_inner(socket, remote_id, remote_addr, None, None)
    }

    /// Stage only while this exact stream and route revision are still current.
    /// A stale owner's request leaves the active and candidate registrations untouched.
    pub fn begin_remote_change_if_current(
        &self,
        expected: &UdxRouteSnapshot,
        socket: &super::socket::UdxSocket,
        remote_id: u32,
        remote_addr: std::net::SocketAddr,
    ) -> UdxResult<UdxRouteChange> {
        self.begin_remote_change_inner(socket, remote_id, remote_addr, None, Some(expected))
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
        self.begin_remote_change_inner(&socket, remote_id, remote_addr, Some(handoff), None)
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
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(windows)]
        state.allow_windows_migration()?;
        self.registration.ensure_no_retained_route()?;
        let generation = state.stage_route_candidate(udp, remote_id, remote_addr, observed_tx)?;
        // Legacy compatibility shim. New code must use a handoff token so a
        // candidate cannot evict an unrelated stream registration.
        if let Err(err) = self
            .registration
            .stage_candidate_legacy_replacing(socket, generation)
        {
            state.rollback_route_candidate(generation);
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
        expected: Option<&UdxRouteSnapshot>,
    ) -> UdxResult<UdxRouteChange> {
        let udp = super::stream::stream_socket_sender(&self.inner, socket)?;
        let (observed_tx, observed_rx) = oneshot::channel();
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(windows)]
        state.allow_windows_migration()?;
        self.registration.ensure_no_retained_route()?;
        if let Some(expected) = expected
            && !snapshot_route(&self.inner, &state)
                .is_some_and(|current| current.same_route(expected))
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "stream route changed before stage",
            )
            .into());
        }
        let generation = state.stage_route_candidate(udp, remote_id, remote_addr, observed_tx)?;
        if let Err(err) = self
            .registration
            .stage_candidate(socket, generation, handoff)
        {
            state.rollback_route_candidate(generation);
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
        self.change_remote_inner(socket, remote_id, remote_addr, StreamRegistration::register)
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
        self.change_remote_inner(
            socket,
            remote_id,
            remote_addr,
            StreamRegistration::register_replacing,
        )
    }

    fn change_remote_inner(
        &self,
        socket: &super::socket::UdxSocket,
        remote_id: u32,
        remote_addr: std::net::SocketAddr,
        register: fn(&StreamRegistration, &super::socket::UdxSocket) -> UdxResult<()>,
    ) -> UdxResult<()> {
        let udp = super::stream::stream_socket_sender(&self.inner, socket)?;
        // All live route mutations serialize on StreamInner before touching registration.
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !state.connected {
            return Err(crate::UdxError::StreamClosed);
        }
        #[cfg(windows)]
        state.allow_windows_migration()?;
        self.registration.ensure_no_retained_route()?;
        register(&self.registration, socket)?;
        state.migrate_route(udp, remote_id, remote_addr)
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
        let capacity_changed = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_capacity_changed
            .clone();
        let mut offset = 0usize;
        let mut wrote_empty = false;
        while offset < data.len() || (data.is_empty() && !wrote_empty) {
            // Register before checking under the stream mutex: an ACK or close
            // cannot be lost between seeing a full queue and awaiting capacity.
            let changed = capacity_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let queued = self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .try_queue_write(&data[offset..])?;
            let Some(queued) = queued else {
                changed.await;
                continue;
            };
            // The caller's frame-order lock stays held across these waits.
            // Acceptance remains distinct from a remote-ACK barrier.
            drop(queued.ack_rx);
            offset += queued.accepted;
            wrote_empty = true;
        }
        Ok(())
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

/// Retained processor ownership for a not-yet-published stream setup.
///
/// Obtained through [`UdxAsyncStream::take_setup_cleanup`] before moving the
/// stream into an asynchronous protocol constructor. This handle does not own
/// the protocol constructor, shared socket, or remote peer. Those owners must
/// be settled separately before retrying a connection.
///
/// Keep this handle in the attempt owner while awaiting cleanup. Cancelling a
/// borrowed cleanup future preserves the exact task and its terminal result.
/// Dropping this handle detaches the task; it neither proves closure nor changes
/// ordinary accepted-write draining. A higher-level cancellation owner must
/// retain it until cleanup completes.
#[must_use = "retain setup cleanup until joined, or explicitly release it after setup succeeds"]
pub struct UdxSetupCleanup {
    control: UdxStreamControl,
    processor: Option<tokio::task::JoinHandle<()>>,
    result: Option<Result<(), String>>,
}

impl UdxSetupCleanup {
    /// Request destruction of this setup stream without discarding its join owner.
    ///
    /// This is appropriate only after abandoning setup, never as normal shutdown
    /// of a successfully published connection with accepted writes to drain.
    pub fn request_destroy(&self) {
        self.control.destroy();
    }

    /// Destroy this failed setup and join its actual local processor.
    ///
    /// Success requires normal processor completion and confirmed cleanup of
    /// its tracked demux registrations. An unobservable removal, including a
    /// poisoned map lock, remains an error. This does not acknowledge remote
    /// closure. Panicked or externally
    /// cancelled tasks remain errors; repeated calls preserve the same result.
    /// No timeout is imposed here: the attempt owner supplies its remaining
    /// deadline and must retain this handle if that deadline expires.
    /// The attempt owner must also settle any other tasks changing this stream's
    /// routes before using the result as a retry barrier; this handle does not
    /// join unrelated holders of the stream control.
    pub async fn destroy_and_join(&mut self) -> io::Result<()> {
        self.request_destroy();
        self.join_processor().await
    }

    async fn join_processor(&mut self) -> io::Result<()> {
        if let Some(result) = &self.result {
            return result.clone().map_err(io::Error::other);
        }
        let processor = self
            .processor
            .as_mut()
            .ok_or_else(|| io::Error::other("setup processor ownership is unavailable"))?;
        let result = match processor.await {
            Ok(()) if self.control.is_closed() && self.control.registration.cleanup_confirmed() => {
                Ok(())
            }
            Ok(()) => Err(
                "setup processor joined without confirmed transport registration cleanup".into(),
            ),
            Err(error) => Err(format!("setup processor did not finish normally: {error}")),
        };
        // No await between observing completion and retaining its receipt.
        self.processor.take();
        self.result = Some(result.clone());
        result.map_err(io::Error::other)
    }

    /// Relinquish setup-only join ownership after successful publication.
    ///
    /// This does not destroy the stream or change normal DropAfterDrain behavior.
    /// The processor continues to own accepted writes until their normal finish.
    pub fn release(self) {}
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

    /// Retain the exact processor task before starting an unpublished protocol setup.
    ///
    /// Returns `None` if the task was already transferred or no processor started.
    /// The caller must keep the returned handle outside the constructor future,
    /// explicitly join failed setup, and release it after successful publication.
    /// This does not alter ordinary stream Drop or stop accepted writes.
    pub fn take_setup_cleanup(&mut self) -> Option<UdxSetupCleanup> {
        let processor = self.processor.take()?;
        Some(UdxSetupCleanup {
            control: self.control(),
            processor: Some(processor),
            result: None,
        })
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
                    return Poll::Ready(Err(io::Error::other(e)));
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

        let queued = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            match inner.try_queue_write(buf).map_err(io::Error::other)? {
                Some(queued) => queued,
                None => {
                    inner.register_write_waker(cx.waker());
                    return Poll::Pending;
                }
            }
        };
        self.pending_acks.push_back(queued.ack_rx);
        Poll::Ready(Ok(queued.accepted))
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
                    return Poll::Ready(Err(io::Error::other(e)));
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

#[cfg(test)]
#[path = "setup_cleanup_tests.rs"]
mod setup_cleanup_tests;

#[cfg(test)]
#[path = "typed_write_cause_tests.rs"]
mod typed_write_cause_tests;
