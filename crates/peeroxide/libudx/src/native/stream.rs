use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Waker;
use std::time::{Duration, Instant};

use tokio::sync::{Notify, mpsc, oneshot, watch};

use super::congestion::CaState;
use super::header::{
    FLAG_DATA, FLAG_DESTROY, FLAG_END, FLAG_HEARTBEAT, FLAG_MESSAGE, FLAG_SACK, HEADER_SIZE,
    Header, SackRange, decode_sack, encode_sack,
};
use crate::error::{Result, UdxError};

// ── Constants ────────────────────────────────────────────────────────────────

/// Default receive window size (4 MB, matches C libudx).
pub(crate) const DEFAULT_RWND: u32 = 4_194_304;

/// IPv4 and UDP header sizes used by libudx path-MTU accounting.
const IPV4_HEADER_SIZE: usize = 20;
const IPV6_HEADER_SIZE: usize = 40;
const UDP_HEADER_SIZE: usize = 8;

/// Baseline IPv4 application payload at `MTU_BASE`.
///
/// libudx treats MTU as the full path MTU, so the payload excludes IP, UDP,
/// and UDX headers. IPv6 is smaller still and is computed dynamically.
pub(crate) const MAX_PAYLOAD: usize = MTU_BASE - IPV4_HEADER_SIZE - UDP_HEADER_SIZE - HEADER_SIZE;
const IPV6_BASE_PAYLOAD: usize = MTU_BASE - IPV6_HEADER_SIZE - UDP_HEADER_SIZE - HEADER_SIZE;

/// Starting MTU (bytes) — matches C libudx `UDX_MTU_BASE`.
pub(crate) const MTU_BASE: usize = 1200;

/// Maximum MTU (bytes) — matches C libudx `UDX_MTU_MAX`.
pub(crate) const MTU_MAX: usize = 1500;

/// Probe size increment (bytes).
pub(crate) const MTU_STEP: usize = 32;

/// Failed probes before settling on current MTU.
pub(crate) const MTU_MAX_PROBES: u32 = 3;

/// Initial retransmission timeout (ms) — matches C libudx.
const INITIAL_RTO_MS: u32 = 1_000;

/// Maximum retransmission timeout (ms) — matches current native libudx.
///
/// udx-native 1.21.1 reaches RTO #1 at ~1s, then every ~2s thereafter.
const MAX_RTO_MS: u32 = 2_000;

/// RTO counter value at which native libudx closes the stream.
///
/// The reference increments through 1..=7 and closes on the seventh timeout.
const MAX_RTO_TIMEOUTS: u32 = 7;
const RTT_MIN_WINDOW: Duration = Duration::from_secs(300);
/// Retry interval for zero-window probes (ms).
const ZERO_WINDOW_PROBE_INTERVAL_MS: u64 = 1_000;

/// Maximum SACK blocks emitted by C libudx (`UDX_MAX_SACKS`). ACK-only SACK
/// packets use a zero data offset, so this is not constrained by the one-byte
/// extension-length field.
const MAX_SACK_RANGES: usize = 50;

/// Maximum number of packet sequence slots accepted ahead of the cumulative
/// receive sequence. The advertised receive window is byte based, but a peer
/// can send zero-length DATA/END packets, so a byte-only bound would still let
/// an authenticated remote grow `recv_buf` without limit. This is the largest
/// packet count a conforming sender can have in flight at the base MSS.
const MAX_RECV_WINDOW_PACKETS: u32 = DEFAULT_RWND / IPV6_BASE_PAYLOAD as u32;
const MAX_APP_READ_EVENTS: usize = MAX_RECV_WINDOW_PACKETS as usize + 2;
const MAX_MESSAGE_EVENTS: usize = 256;
/// Maximum UDX MESSAGE payload that fits in a portable UDP datagram:
/// 65,535-byte IPv4 packet ceiling minus the 20-byte IPv4, 8-byte UDP, and
/// 20-byte UDX headers.
pub(crate) const MAX_MESSAGE_BYTES: usize = 65_487;

/// Hard upper bound for reliable wire bytes accepted from `AsyncWrite` but
/// not yet cumulatively acknowledged by the peer.
pub(crate) const MAX_SEND_BUFFER_BYTES: usize = DEFAULT_RWND as usize * 2;

/// Maximum accepted RTT sample (ms) — prevents outlier corruption.
const MAX_RTT_MS: u32 = 30_000;

/// Far-future duration used to effectively disable a timer.
const FAR_FUTURE: std::time::Duration = std::time::Duration::from_secs(86_400);

// ── MTU Probing State ────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MtuState {
    Base,
    Search,
    SearchComplete,
}

// ── Sequence number comparison ───────────────────────────────────────────────

/// Returns true if sequence number `a` is strictly after `b` (handles u32 wraparound).
#[inline]
fn seq_after(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b)) as i32 > 0
}

#[inline]
fn seq_in_range(seq: u32, start: u32, end: u32) -> bool {
    let span = end.wrapping_sub(start);
    span != 0 && seq.wrapping_sub(start) < span
}

/// Validate the variable-width area between the fixed UDX header and payload.
/// Invalid extension lengths must be rejected before ACK or receive sequence
/// state is mutated, otherwise a truncated DATA packet can be acknowledged as
/// successfully received.
#[inline]
fn has_valid_packet_layout(header: &Header, packet_len: usize) -> bool {
    header.payload_offset() <= packet_len
}

// ── Packet types ─────────────────────────────────────────────────────────────

pub(crate) struct IncomingPacket {
    pub data: Vec<u8>,
    pub addr: SocketAddr,
    pub socket_id: u64,
}

pub(crate) enum StreamEvent {
    Data(Vec<u8>),
    End,
}

// ── Reliability types ────────────────────────────────────────────────────────

/// A sent packet stored in the outgoing buffer for potential retransmission.
struct SentPacket {
    /// Full wire-format packet bytes (header + payload).
    packet: Vec<u8>,
    /// When this packet was (last) sent — for RTT measurement on first send.
    time_sent: Instant,
    /// Number of times this packet has been retransmitted.
    retransmit_count: u32,
    /// Whether this packet has been selectively acknowledged via SACK.
    sacked: bool,
    /// Whether this packet was sent as an MTU probe (oversized via data_offset padding).
    is_mtu_probe: bool,
    /// Whether this packet has been detected as lost (SACK gap analysis).
    lost: bool,
    rate_info: Option<super::congestion::rate::PacketRateInfo>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RecoveryTimer {
    Rto,
    RackReo,
    Tlp,
}

/// A received out-of-order packet buffered until gaps are filled.
struct RecvdPacket {
    payload: Vec<u8>,
    flags: u8,
}

struct QueuedPacket {
    packet: Vec<u8>,
    seq: u32,
    remote_addr: SocketAddr,
}

const PROOF_TAG: &[u8] = b"peeroxide/late-lan/v1";
const PROOF_LEN: usize = PROOF_TAG.len() + 16 + 32;

pub(crate) fn nonce_message(cookie: [u8; 16], secret: [u8; 32]) -> [u8; PROOF_LEN] {
    let mut message = [0; PROOF_LEN];
    message[..PROOF_TAG.len()].copy_from_slice(PROOF_TAG);
    message[PROOF_TAG.len()..PROOF_TAG.len() + 16].copy_from_slice(&cookie);
    message[PROOF_TAG.len() + 16..].copy_from_slice(&secret);
    message
}

fn proof_message<'a>(header: &Header, packet: &'a [u8]) -> Option<&'a [u8]> {
    if header.type_flags != FLAG_MESSAGE
        || header.data_offset != 0
        || packet.len() != HEADER_SIZE + PROOF_LEN
    {
        return None;
    }
    packet[HEADER_SIZE..].strip_prefix(PROOF_TAG)
}

struct CandidateNonce {
    cookie: [u8; 16],
    result: Option<oneshot::Sender<[u8; 32]>>,
}

pub(crate) struct CandidateRoute {
    pub(crate) generation: u64,
    pub(crate) udp: super::socket::SocketSender,
    pub(crate) remote_id: u32,
    pub(crate) remote_addr: SocketAddr,
    observed_tx: Option<oneshot::Sender<()>>,
    nonce: Option<CandidateNonce>,
}

/// Tracks a pending write awaiting remote acknowledgement.
pub(crate) struct PendingWrite {
    pub(crate) ack_threshold: u32,
    pub(crate) tx: Option<oneshot::Sender<Result<()>>>,
}

/// Notification from the send path to the processor task.
pub(crate) enum StreamNotify {
    DataQueued,
    WindowUpdate,
    DropAfterDrain,
    Destroy,
}

type WriteSenders = Vec<Option<oneshot::Sender<Result<()>>>>;
type AckedRateInfo = Vec<(u32, super::congestion::rate::PacketRateInfo, Instant)>;
type StreamMap = Arc<Mutex<std::collections::HashMap<u32, mpsc::Sender<IncomingPacket>>>>;

struct RegisteredSocket {
    socket: super::socket::UdxSocket,
    map: StreamMap,
    rollback_owner: Option<mpsc::Sender<IncomingPacket>>,
}

/// One-shot capability for transferring a temporary stream's demux slot to
/// another authenticated stream with the same local UDX id.
///
/// Tokens can only be created by the stream that currently owns the slot.
/// Migration validates that ownership again atomically before replacing it.
pub struct UdxStreamHandoff {
    pub(crate) socket: super::socket::UdxSocket,
    local_id: u32,
    expected_tx: mpsc::Sender<IncomingPacket>,
}

struct RetainedRoute {
    recover: bool,
    window_probe_pending: bool,
    registration: RegisteredSocket,
    sender: super::socket::SocketSender,
    remote_id: u32,
    remote_addr: SocketAddr,
}

struct RegistrationState {
    #[cfg(windows)]
    pinned: Option<std::sync::Weak<super::admission::Reliable>>,
    active: Option<RegisteredSocket>,
    retained: Option<RetainedRoute>,
    candidate: Option<(u64, RegisteredSocket)>,
}

pub(crate) struct StreamRegistration {
    local_id: u32,
    incoming_tx: mpsc::Sender<IncomingPacket>,
    state: Mutex<RegistrationState>,
    cleanup_unobserved: AtomicBool,
}

impl StreamRegistration {
    fn new(local_id: u32, incoming_tx: mpsc::Sender<IncomingPacket>) -> Self {
        Self {
            local_id,
            incoming_tx,
            state: Mutex::new(RegistrationState {
                #[cfg(windows)]
                pinned: None,
                active: None,
                retained: None,
                candidate: None,
            }),
            cleanup_unobserved: AtomicBool::new(false),
        }
    }

    pub(crate) fn register(&self, socket: &super::socket::UdxSocket) -> Result<()> {
        socket.register_stream(self.local_id, self.incoming_tx.clone())?;
        self.install_active(socket);
        Ok(())
    }

    pub(crate) fn register_replacing(&self, socket: &super::socket::UdxSocket) -> Result<()> {
        socket.replace_stream(self.local_id, self.incoming_tx.clone())?;
        self.install_active(socket);
        Ok(())
    }

    fn install_active(&self, socket: &super::socket::UdxSocket) {
        let route = RegisteredSocket {
            socket: socket.clone(),
            map: socket.streams_ref(),
            rollback_owner: None,
        };
        let current_map = socket.streams_ref();
        let (old, pending) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (state.active.replace(route), state.candidate.take())
        };
        if let Some((_, pending)) = pending
            && !Arc::ptr_eq(&pending.map, &current_map)
            && !old
                .as_ref()
                .is_some_and(|old| Arc::ptr_eq(&pending.map, &old.map))
        {
            rollback_registered_socket(&pending, self.local_id, &self.incoming_tx);
        }
        if let Some(old) = old {
            if !Arc::ptr_eq(&old.map, &current_map) {
                self.unregister_owned(&old.map);
            }
        }
    }

    pub(crate) fn stage_candidate(
        &self,
        socket: &super::socket::UdxSocket,
        generation: u64,
        handoff: Option<UdxStreamHandoff>,
    ) -> Result<()> {
        let rollback_owner = if let Some(handoff) = handoff {
            if handoff.local_id != self.local_id
                || !Arc::ptr_eq(&handoff.socket.streams_ref(), &socket.streams_ref())
            {
                return Err(UdxError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "UDX handoff token does not match candidate socket/id",
                )));
            }
            socket.replace_stream_if_same(
                self.local_id,
                &handoff.expected_tx,
                self.incoming_tx.clone(),
            )?;
            Some(handoff.expected_tx)
        } else {
            socket.register_stream(self.local_id, self.incoming_tx.clone())?;
            None
        };

        let route = RegisteredSocket {
            socket: socket.clone(),
            map: socket.streams_ref(),
            rollback_owner,
        };
        let previous = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.candidate.replace((generation, route))
        };
        if let Some((_, previous)) = previous {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let shared_with_active = state
                .active
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(&active.map, &previous.map));
            drop(state);
            if !shared_with_active {
                rollback_registered_socket(&previous, self.local_id, &self.incoming_tx);
            }
        }
        Ok(())
    }

    pub(crate) fn stage_candidate_legacy_replacing(
        &self,
        socket: &super::socket::UdxSocket,
        generation: u64,
    ) -> Result<()> {
        socket.replace_stream(self.local_id, self.incoming_tx.clone())?;
        let route = RegisteredSocket {
            socket: socket.clone(),
            map: socket.streams_ref(),
            rollback_owner: None,
        };
        let previous = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.candidate.replace((generation, route))
        };
        if let Some((_, previous)) = previous {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let shared_with_active = state
                .active
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(&active.map, &previous.map));
            drop(state);
            if !shared_with_active {
                rollback_registered_socket(&previous, self.local_id, &self.incoming_tx);
            }
        }
        Ok(())
    }

    pub(crate) fn ensure_no_retained_route(&self) -> Result<()> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.retained.is_some() {
            return Err(UdxError::Io(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "a standby route is already retained",
            )));
        }
        Ok(())
    }

    pub(crate) fn commit_candidate(
        &self,
        generation: u64,
        install_sender: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        self.commit_candidate_with_prior(generation, None, install_sender)
    }

    pub(crate) fn commit_candidate_with_prior(
        &self,
        generation: u64,
        prior: Option<(super::socket::SocketSender, u32, SocketAddr, bool)>,
        install_sender: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let (old, new) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some((candidate_generation, _)) = state.candidate.as_ref() else {
                return Err(UdxError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "UDX route candidate no longer exists",
                )));
            };
            if *candidate_generation != generation {
                return Err(UdxError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "UDX route candidate generation mismatch",
                )));
            }
            if prior.is_some() && (state.retained.is_some() || state.active.is_none()) {
                return Err(UdxError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "no exclusive active route to retain",
                )));
            }
            // Pin both demux slots through sender publication. Two migrations may
            // acquire socket maps in opposite directions, so contention cancels
            // this optional promotion and leaves the working route untouched.
            let maps = prior.as_ref().map(|_| {
                let active = Arc::clone(&state.active.as_ref().unwrap().map);
                let candidate = Arc::clone(&state.candidate.as_ref().unwrap().1.map);
                let distinct = !Arc::ptr_eq(&active, &candidate);
                (active, distinct.then_some(candidate))
            });
            let mut owned_slots = Vec::with_capacity(if maps.is_some() { 2 } else { 0 });
            if let Some((active, candidate)) = &maps {
                for map in std::iter::once(active).chain(candidate.iter()) {
                    let slots = map.try_lock().map_err(|_| {
                        UdxError::Io(std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            "UDX route socket map is busy",
                        ))
                    })?;
                    if !slots
                        .get(&self.local_id)
                        .is_some_and(|tx| tx.same_channel(&self.incoming_tx))
                    {
                        return Err(UdxError::Io(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "UDX route socket registration was replaced",
                        )));
                    }
                    owned_slots.push(slots);
                }
            }
            install_sender()?;
            let (_, candidate) = state
                .candidate
                .take()
                .expect("validated candidate under lock");
            let old = state.active.replace(candidate);
            if let Some((sender, remote_id, remote_addr, recover)) = prior {
                state.retained = Some(RetainedRoute {
                    recover,
                    window_probe_pending: false,
                    registration: old.expect("validated active registration"),
                    sender,
                    remote_id,
                    remote_addr,
                });
                return Ok(());
            }
            let new_map = state.active.as_ref().map(|route| Arc::clone(&route.map));
            (old, new_map)
        };
        if let (Some(old), Some(new_map)) = (old, new)
            && !Arc::ptr_eq(&old.map, &new_map)
        {
            self.unregister_owned(&old.map);
        }
        Ok(())
    }

    // Called with StreamInner held. An old or replaced registration cannot admit a packet.
    fn standby_reply_path(
        &self,
        source: (u64, SocketAddr),
    ) -> Option<(super::socket::SocketSender, SocketAddr, u32)> {
        let state = self.state.lock().ok()?;
        let retained = state.retained.as_ref()?;
        if !retained.recover || source != (retained.sender.socket_id, retained.remote_addr) {
            return None;
        }
        let owners = retained.registration.map.lock().ok()?;
        owners
            .get(&self.local_id)?
            .same_channel(&self.incoming_tx)
            .then(|| {
                (
                    retained.sender.clone(),
                    retained.remote_addr,
                    retained.remote_id,
                )
            })
    }

    fn note_window_response(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(retained) = &mut state.retained {
            retained.window_probe_pending = false;
        }
    }

    fn restore_on_stall(&self, inner: &mut StreamInner, zero_window: bool) {
        #[cfg(windows)]
        if inner.allow_windows_migration().is_err() {
            return;
        }
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(retained) = state.retained.as_mut().filter(|r| r.recover) else {
                return;
            };
            if zero_window && !retained.window_probe_pending {
                retained.window_probe_pending = true;
                return;
            }
            // One attempt per retained generation, including a stale demux owner.
            retained.recover = false;
        }
        if self.restore_prior(inner).is_ok() {
            inner.rto_timeouts = 0;
        }
    }

    pub(crate) fn restore_prior(&self, inner: &mut StreamInner) -> Result<()> {
        #[cfg(windows)]
        inner.allow_windows_migration()?;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let retained = state.retained.as_ref().ok_or_else(|| {
            UdxError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no retained route on this stream",
            ))
        })?;
        // The stream lock serializes migration. Check the demux owner, too:
        // a replaced slot cannot be reclaimed using an old route snapshot.
        let map = Arc::clone(&retained.registration.map);
        let slots = map.lock().unwrap_or_else(|e| e.into_inner());
        if !slots
            .get(&self.local_id)
            .is_some_and(|tx| tx.same_channel(&self.incoming_tx))
        {
            return Err(UdxError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "standby socket registration was replaced",
            )));
        }
        inner.migrate_route(
            retained.sender.clone(),
            retained.remote_id,
            retained.remote_addr,
        )?;
        let retained = state
            .retained
            .take()
            .expect("validated standby registration");
        let retired = state.active.replace(retained.registration);
        drop(slots);
        if let Some(retired) = retired
            && !Arc::ptr_eq(&map, &retired.map)
        {
            self.unregister_owned(&retired.map);
        }
        Ok(())
    }

    pub(crate) fn owns_candidate(&self, generation: u64) -> bool {
        let Ok(state) = self.state.lock() else {
            return false;
        };
        let Some((current, route)) = &state.candidate else {
            return false;
        };
        *current == generation
            && route.map.lock().is_ok_and(|map| {
                map.get(&self.local_id)
                    .is_some_and(|owner| owner.same_channel(&self.incoming_tx))
            })
    }

    pub(crate) fn rollback_candidate(&self, generation: u64) {
        let candidate = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state
                .candidate
                .as_ref()
                .is_some_and(|(candidate_generation, _)| *candidate_generation == generation)
            {
                state.candidate.take().map(|(_, route)| route)
            } else {
                None
            }
        };
        if let Some(candidate) = candidate {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let shared_with_active = state
                .active
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(&active.map, &candidate.map));
            drop(state);
            if !shared_with_active {
                rollback_registered_socket(&candidate, self.local_id, &self.incoming_tx);
            }
        }
    }

    fn unregister_owned(&self, streams: &StreamMap) {
        if !unregister_stream_if_same(streams, self.local_id, &self.incoming_tx) {
            self.cleanup_unobserved.store(true, Ordering::Release);
        }
    }

    pub(crate) fn cleanup_confirmed(&self) -> bool {
        if self.cleanup_unobserved.load(Ordering::Acquire) {
            return false;
        }
        match self.state.lock() {
            Ok(state) => {
                state.active.is_none() && state.candidate.is_none() && state.retained.is_none()
            }
            Err(_) => false,
        }
    }

    #[cfg(windows)]
    pub(super) fn with_exclusive_original<T>(
        &self,
        original: &Arc<super::socket::UdxSocketInner>,
        producer: &Arc<super::admission::Reliable>,
        act: impl FnOnce() -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let stale = || std::io::Error::other("original demux ownership changed");
        let mut state = self.state.lock().map_err(|_| stale())?;
        if state.candidate.is_some() || state.retained.is_some() {
            return Err(stale());
        }
        let slot = state
            .active
            .as_ref()
            .filter(|slot| slot.socket.matches_original(original))
            .ok_or_else(stale)?;
        let map = slot.map.clone();
        let slots = map.lock().map_err(|_| stale())?;
        if !slots
            .get(&self.local_id)
            .is_some_and(|tx| tx.same_channel(&self.incoming_tx))
        {
            return Err(stale());
        }
        let value = act()?;
        state.pinned = Some(Arc::downgrade(producer));
        Ok(value)
    }
    pub(crate) fn unregister_all(&self) {
        let (active, candidate, retained) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            #[cfg(windows)]
            if let Some(p) = state.pinned.take().and_then(|p| p.upgrade()) {
                p.end()
            }
            (
                state.active.take(),
                state.candidate.take().map(|(_, route)| route),
                state.retained.take(),
            )
        };
        if let Some(retained) = retained {
            self.unregister_owned(&retained.registration.map);
        }
        if let Some(active) = active {
            self.unregister_owned(&active.map);
        }
        if let Some(candidate) = candidate {
            self.unregister_owned(&candidate.map);
        }
    }

    pub(crate) fn current_socket(&self) -> Option<super::socket::UdxSocket> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .as_ref()
            .map(|route| route.socket.clone())
    }
}

fn rollback_registered_socket(
    route: &RegisteredSocket,
    local_id: u32,
    current_tx: &mpsc::Sender<IncomingPacket>,
) {
    let mut map = route.map.lock().unwrap_or_else(|e| e.into_inner());
    if !map
        .get(&local_id)
        .is_some_and(|registered| registered.same_channel(current_tx))
    {
        return;
    }
    match &route.rollback_owner {
        Some(previous) if !previous.is_closed() => {
            map.insert(local_id, previous.clone());
        }
        _ => {
            map.remove(&local_id);
        }
    }
}

fn unregister_stream_if_same(
    streams: &StreamMap,
    local_id: u32,
    expected: &mpsc::Sender<IncomingPacket>,
) -> bool {
    let Ok(mut map) = streams.lock() else {
        return false;
    };
    let should_remove = map
        .get(&local_id)
        .is_some_and(|current| current.same_channel(expected));
    if should_remove {
        map.remove(&local_id);
    }
    true
}
type FirewallHook =
    Box<dyn FnOnce(&super::socket::UdxSocket, u16, std::net::IpAddr) -> bool + Send>;

// ── StreamInner ──────────────────────────────────────────────────────────────

#[derive(Default)]
pub(crate) struct StreamTrafficCounters {
    bytes_tx: AtomicU64,
    packets_tx: AtomicU64,
    bytes_rx: AtomicU64,
    packets_rx: AtomicU64,
}

impl StreamTrafficCounters {
    pub(crate) fn record_send(&self, bytes: usize) {
        self.bytes_tx.fetch_add(bytes as u64, Ordering::Relaxed);
        self.packets_tx.fetch_add(1, Ordering::Relaxed);
    }

    fn record_recv(&self, bytes: usize) {
        self.bytes_rx.fetch_add(bytes as u64, Ordering::Relaxed);
        self.packets_rx.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> (u64, u64, u64, u64) {
        (
            self.bytes_tx.load(Ordering::Relaxed),
            self.packets_tx.load(Ordering::Relaxed),
            self.bytes_rx.load(Ordering::Relaxed),
            self.packets_rx.load(Ordering::Relaxed),
        )
    }
}

pub(crate) struct StreamInner {
    // ── Connection identity ──
    pub(crate) remote_id: u32,
    pub(crate) remote_addr: Option<SocketAddr>,
    /// Active-route identity; exhaustion permanently disables provenance snapshots.
    pub(crate) route_revision: Option<u64>,
    pub(crate) connected: bool,
    /// True once `prepare_end()` has been called (FIN queued).
    ended: bool,

    // ── Send state ──
    pub(crate) next_seq: u32,
    pub(crate) pending_writes: Vec<PendingWrite>,
    /// Sent packets awaiting ACK, keyed by sequence number.
    outgoing: BTreeMap<u32, SentPacket>,

    // ── Receive state ──
    pub(crate) next_remote_seq: u32,
    /// Highest cumulative ACK received from remote.
    remote_acked: u32,
    /// Out-of-order receive buffer, keyed by sequence number.
    recv_buf: BTreeMap<u32, RecvdPacket>,
    /// Bytes retained by the transport while waiting for an earlier sequence.
    recv_out_of_order_bytes: usize,
    /// In-order bytes accepted from the remote but not yet consumed by the
    /// application. These bytes still consume receive-window capacity.
    recv_app_bytes: usize,
    /// Coalesce application-read window updates into at most one queued
    /// processor notification.
    window_update_pending: bool,
    /// Application/stream bytes accepted for transmission.
    pub(crate) raw_bytes_written: u64,
    /// Application/stream bytes delivered from the remote peer.
    pub(crate) raw_bytes_read: u64,
    /// Full UDX datagram counters, matching `udx-native` stream observability.
    pub(crate) traffic: Arc<StreamTrafficCounters>,

    // ── RTT estimation (Jacobson/Karels, matching C libudx constants) ──
    srtt: u32,
    rttvar: u32,
    rto: u32,
    rto_timeouts: u32,
    retransmit_count: u64,
    fast_recovery_count: u64,

    // ── RACK/TLP recovery state (RFC 8985, matching C libudx) ──
    rtt_min: u32,
    rtt_min_samples: VecDeque<(Instant, u32)>,
    rack_rtt: u32,
    rack_time_sent: Option<Instant>,
    rack_next_seq: u32,
    rack_fack: u32,
    reordering_seen: bool,
    sacks: u32,
    tlp_permitted: bool,
    tlp_in_flight: bool,
    tlp_is_retrans: bool,
    tlp_end_seq: u32,

    // ── Flow control ──
    /// Remote's last advertised receive window.
    send_rwnd: u32,
    /// Peer packet sequence associated with the latest accepted window update.
    /// Matches C libudx's `send_wl1` stale-window guard.
    send_wl1: u32,
    /// Peer cumulative ACK associated with the latest accepted window update.
    /// Matches C libudx's `send_wl2` stale-window guard.
    send_wl2: u32,

    // ── MTU probing state ──
    pub(crate) mtu_state: MtuState,
    pub(crate) mtu: usize,
    pub(crate) mtu_probe_size: usize,
    pub(crate) mtu_probe_count: u32,
    pub(crate) mtu_probe_wanted: bool,
    pub(crate) mtu_max: usize,
    /// Whether the active socket path uses IPv6 outer headers. libudx stores
    /// IPv4 destinations as v4-mapped IPv6 when a dual-stack IPv6 socket is
    /// used, so this follows the socket path rather than only the destination.
    pub(crate) route_ipv6: bool,

    // ── IO ──
    pub(crate) udp: Option<super::socket::SocketSender>,
    pub(crate) candidate_route: Option<CandidateRoute>,
    reserved_proof_messages: bool,
    pub(crate) next_route_generation: u64,
    pub(crate) read_tx: mpsc::Sender<StreamEvent>,
    pub(crate) message_tx: mpsc::Sender<Vec<u8>>,
    close_tx: Option<oneshot::Sender<()>>,
    pub(crate) close_watch_tx: watch::Sender<bool>,
    pub(crate) notify_tx: Option<mpsc::UnboundedSender<StreamNotify>>,

    // ── Congestion control (BBR) ──
    pub(crate) congestion: super::congestion::CongestionController,
    send_queue: VecDeque<QueuedPacket>,
    send_buffer_bytes: usize,
    write_waker: Option<Waker>,
    ack_notify: Arc<Notify>,
    pub(crate) write_capacity_changed: Arc<Notify>,

    // ── Relay ──
    relay_target: Option<Arc<Mutex<StreamInner>>>,

    // ── Firewall hook (set_firewall_hook path) ──
    /// Single-fire hook invoked on the first incoming packet when the stream
    /// starts in listening mode (via `set_firewall_hook`). On `true` the stream
    /// adopts the packet's source as `remote_addr` and transitions to connected.
    firewall_hook: Option<FirewallHook>,
    /// Retained socket clone supplied to `set_firewall_hook`; forwarded to the
    /// hook and cleared after the hook fires.
    firewall_socket: Option<super::socket::UdxSocket>,
}

impl StreamInner {
    #[cfg(windows)]
    pub(super) fn allow_windows_migration(&self) -> Result<()> {
        if let Some(p) = self.udp.as_ref().and_then(|s| s.reliable.as_ref()) {
            p.allows_migration()?;
        }
        Ok(())
    }
    fn advance_route_revision(&mut self) {
        self.route_revision = self
            .route_revision
            .and_then(|revision| revision.checked_add(1));
    }

    // ── Stream termination ──────────────────────────────────────────────────

    pub(crate) fn is_closed(&self) -> bool {
        self.close_tx.is_none()
    }

    pub(crate) fn terminate_immediately(&mut self) {
        self.terminate();
        if let Some(tx) = self.close_tx.take() {
            let _ = tx.send(());
        }
        self.close_watch_tx.send_replace(true);
    }

    /// Drain all pending writes with `StreamClosed`, mark the stream
    /// disconnected, and drop `notify_tx` so future sends fail fast.
    /// Idempotent — safe to call more than once.
    pub(crate) fn terminate(&mut self) {
        #[cfg(windows)]
        if let Some(p) = self.udp.as_ref().and_then(|s| s.reliable.as_ref()) {
            p.end();
        }
        self.connected = false;
        self.notify_tx = None;
        self.send_buffer_bytes = 0;
        if let Some(waker) = self.write_waker.take() {
            waker.wake();
        }
        self.ack_notify.notify_one();
        self.write_capacity_changed.notify_waiters();

        for mut pw in self.pending_writes.drain(..) {
            if let Some(tx) = pw.tx.take() {
                let _ = tx.send(Err(UdxError::StreamClosed));
            }
        }
    }

    fn ack_route(
        &self,
        standby: Option<&(super::socket::SocketSender, SocketAddr, u32)>,
    ) -> (Option<super::socket::SocketSender>, Option<SocketAddr>, u32) {
        match standby {
            Some((udp, address, remote_id)) => (Some(udp.clone()), Some(*address), *remote_id),
            None => (self.udp.clone(), self.remote_addr, self.remote_id),
        }
    }

    /// Current receive window advertised to the remote peer.
    pub(crate) fn advertised_recv_window(&self) -> u32 {
        let unread = self
            .recv_out_of_order_bytes
            .saturating_add(self.recv_app_bytes);
        DEFAULT_RWND.saturating_sub(u32::try_from(unread).unwrap_or(u32::MAX))
    }

    pub(crate) fn app_consumed(&mut self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        self.recv_app_bytes = self.recv_app_bytes.saturating_sub(bytes);
        if self.window_update_pending {
            return;
        }
        let Some(tx) = self.notify_tx.as_ref() else {
            return;
        };
        if tx.send(StreamNotify::WindowUpdate).is_ok() {
            self.window_update_pending = true;
        }
    }

    pub(crate) fn migrate_route(
        &mut self,
        udp: super::socket::SocketSender,
        remote_id: u32,
        remote_addr: SocketAddr,
    ) -> Result<()> {
        if !self.connected {
            return Err(UdxError::StreamClosed);
        }

        let route_ipv6 = udp.is_ipv6();
        let link_mtu = udp.link_mtu(remote_addr);
        self.candidate_route = None;
        self.udp = Some(udp);
        self.remote_id = remote_id;
        self.remote_addr = Some(remote_addr);
        self.advance_route_revision();
        self.reset_mtu_for_route(route_ipv6, link_mtu);
        self.firewall_hook = None;
        self.firewall_socket = None;

        for queued in &mut self.send_queue {
            queued.remote_addr = remote_addr;
            if queued.packet.len() >= 8 {
                queued.packet[4..8].copy_from_slice(&remote_id.to_le_bytes());
            }
        }
        for sent in self.outgoing.values_mut() {
            if sent.packet.len() >= 8 {
                sent.packet[4..8].copy_from_slice(&remote_id.to_le_bytes());
            }
        }

        if let Some(ref tx) = self.notify_tx {
            let _ = tx.send(StreamNotify::DataQueued);
        }
        Ok(())
    }

    pub(crate) fn stage_route_candidate(
        &mut self,
        udp: super::socket::SocketSender,
        remote_id: u32,
        remote_addr: SocketAddr,
        observed_tx: oneshot::Sender<()>,
    ) -> Result<u64> {
        if !self.connected {
            return Err(UdxError::StreamClosed);
        }
        if self.candidate_route.is_some() {
            return Err(UdxError::Io(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "UDX route change already in progress",
            )));
        }
        let generation = self.next_route_generation;
        self.next_route_generation = self.next_route_generation.wrapping_add(1).max(1);
        self.candidate_route = Some(CandidateRoute {
            generation,
            udp,
            remote_id,
            remote_addr,
            observed_tx: Some(observed_tx),
            nonce: None,
        });
        Ok(generation)
    }

    pub(crate) fn nonce_armed(&self, generation: u64) -> bool {
        self.candidate_route
            .as_ref()
            .is_some_and(|c| c.generation == generation && c.nonce.is_some())
    }

    pub(crate) fn arm_nonce(
        &mut self,
        generation: u64,
        cookie: [u8; 16],
    ) -> Result<oneshot::Receiver<[u8; 32]>> {
        let active = self
            .udp
            .as_ref()
            .zip(self.remote_addr)
            .map(|(udp, addr)| (udp.socket_id, addr));
        let candidate = self
            .candidate_route
            .as_mut()
            .filter(|c| c.generation == generation)
            .ok_or_else(|| UdxError::Io(std::io::Error::other("candidate changed")))?;
        if active == Some((candidate.udp.socket_id, candidate.remote_addr))
            || candidate.nonce.is_some()
        {
            return Err(UdxError::Io(std::io::Error::other(
                "proof needs a fresh distinct candidate",
            )));
        }
        let (result, receive) = oneshot::channel();
        candidate.nonce = Some(CandidateNonce {
            cookie,
            result: Some(result),
        });
        self.reserved_proof_messages = true;
        Ok(receive)
    }

    pub(crate) fn candidate_probe(
        &self,
        generation: u64,
    ) -> Result<(super::socket::SocketSender, SocketAddr, u32, u32, u32, u32)> {
        let candidate = self
            .candidate_route
            .as_ref()
            .filter(|candidate| candidate.generation == generation)
            .ok_or_else(|| {
                UdxError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "UDX route candidate no longer exists",
                ))
            })?;
        Ok((
            candidate.udp.clone(),
            candidate.remote_addr,
            candidate.remote_id,
            self.next_seq,
            self.advertised_recv_window(),
            self.next_remote_seq,
        ))
    }

    pub(crate) fn rollback_route_candidate(&mut self, generation: u64) {
        if self
            .candidate_route
            .as_ref()
            .is_some_and(|candidate| candidate.generation == generation)
        {
            self.candidate_route = None;
        }
    }

    pub(crate) fn commit_route_candidate(&mut self, generation: u64) -> Result<()> {
        let candidate = self
            .candidate_route
            .take_if(|candidate| candidate.generation == generation)
            .ok_or_else(|| {
                UdxError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "UDX route candidate no longer exists",
                ))
            })?;
        self.migrate_route(candidate.udp, candidate.remote_id, candidate.remote_addr)
    }

    // ── MTU ──────────────────────────────────────────────────────────────────

    fn outer_header_size(&self) -> usize {
        UDP_HEADER_SIZE
            + if self.route_ipv6 {
                IPV6_HEADER_SIZE
            } else {
                IPV4_HEADER_SIZE
            }
    }

    pub(crate) fn max_payload(&self) -> usize {
        self.mtu
            .saturating_sub(self.outer_header_size() + HEADER_SIZE)
    }

    fn reset_mtu_for_route(&mut self, route_ipv6: bool, link_mtu: Option<usize>) {
        self.route_ipv6 = route_ipv6;
        self.mtu = MTU_BASE;
        self.mtu_probe_count = 0;
        // Current libudx first confirms the base MTU with a zero-padding probe,
        // then advances by MTU_STEP. Keeping this at MTU_BASE is observable in
        // probe timing and avoids skipping the reference state-machine stage.
        self.mtu_probe_size = MTU_BASE;
        self.mtu_probe_wanted = false;
        self.mtu_max = link_mtu.filter(|mtu| *mtu <= MTU_MAX).unwrap_or(MTU_MAX);
        self.mtu_state = if self.mtu_max <= MTU_BASE {
            MtuState::SearchComplete
        } else {
            MtuState::Base
        };
        let new_mss = self.max_payload();
        self.congestion.on_mtu_change(new_mss);
    }

    pub(crate) fn write_capacity_payload(&self) -> usize {
        let available = MAX_SEND_BUFFER_BYTES.saturating_sub(self.send_buffer_bytes);
        if available <= HEADER_SIZE {
            return 0;
        }
        let max_payload = self.max_payload();
        let packet_size = max_payload + HEADER_SIZE;
        let full_packets = available / packet_size;
        let remainder = available % packet_size;
        full_packets
            .saturating_mul(max_payload)
            .saturating_add(remainder.saturating_sub(HEADER_SIZE).min(max_payload))
    }

    pub(crate) fn register_write_waker(&mut self, waker: &Waker) {
        if self
            .write_waker
            .as_ref()
            .is_some_and(|current| current.will_wake(waker))
        {
            return;
        }
        self.write_waker = Some(waker.clone());
    }

    /// Inflate a DATA packet to `mtu_probe_size` by inserting zero padding after the header.
    /// Sets `data_offset` so the receiver skips the padding via `payload_offset()`.
    /// Returns `true` if the packet was successfully probeified.
    fn mtu_probeify_packet(&mut self, packet: &mut Vec<u8>) -> bool {
        if packet.len() < HEADER_SIZE {
            return false;
        }
        let target_size = self.mtu_probe_size;
        let current_path_size = packet.len().saturating_add(self.outer_header_size());
        if target_size < current_path_size {
            return false;
        }

        let padding = target_size - current_path_size;
        // data_offset is u8 — can only pad up to 255 bytes.
        // This naturally limits probing to nearly-full packets (matching C libudx).
        if padding > 255 {
            return false;
        }
        // Insert padding between header and payload: shift payload right
        let payload = packet[HEADER_SIZE..].to_vec();
        packet.truncate(HEADER_SIZE);
        packet.extend(std::iter::repeat_n(0u8, padding));
        packet.extend_from_slice(&payload);

        // Set data_offset in header byte [3]
        packet[3] = padding as u8;

        self.mtu_probe_wanted = false;
        tracing::trace!(probe_size = target_size, padding, "mtu: probeify");
        true
    }

    fn on_mtu_probe_acked(&mut self) {
        self.mtu = self.mtu_probe_size;
        self.mtu_probe_count = 0;
        self.mtu_probe_size += MTU_STEP;

        if self.mtu_probe_size > self.mtu_max {
            self.mtu_probe_size = self.mtu_max;
        }

        if self.mtu >= self.mtu_max {
            self.mtu_state = MtuState::SearchComplete;
        } else {
            self.mtu_probe_wanted = true;
        }

        let new_mss = self.max_payload();
        self.congestion.on_mtu_change(new_mss);
        tracing::debug!(new_mtu = self.mtu, new_mss, state = ?self.mtu_state, "mtu: probe acked");
    }

    // ── Write preparation ────────────────────────────────────────────────────

    fn validate_write(&self) -> Result<()> {
        if self.is_closed() {
            return Err(UdxError::StreamClosed);
        }
        if !self.connected && self.firewall_hook.is_none() {
            return Err(UdxError::Io(std::io::Error::other("stream not connected")));
        }
        if self.ended {
            return Err(UdxError::Io(std::io::Error::other(
                "stream already shut down",
            )));
        }
        self.udp.as_ref().ok_or(UdxError::StreamClosed)?;
        Ok(())
    }

    /// Admit a prefix while capacity, sequence allocation, MTU and route are
    /// protected by one lock. Empty writes retain their single DATA packet.
    pub(crate) fn try_queue_write(&mut self, data: &[u8]) -> Result<Option<QueuedWrite>> {
        self.validate_write()?;
        let capacity = self.write_capacity_payload();
        if capacity == 0 {
            return Ok(None);
        }
        let accepted = data.len().min(capacity);
        let max_payload = self.max_payload();
        let prep = self.prepare_write(accepted)?;
        let mut packets = Vec::with_capacity(accepted.div_ceil(max_payload).max(1));
        if accepted == 0 {
            packets.push((
                prep.first_seq,
                build_data_packet_with_window(
                    prep.remote_id,
                    prep.first_seq,
                    prep.current_ack,
                    prep.recv_window,
                    &[],
                ),
            ));
        } else {
            for (index, chunk) in data[..accepted].chunks(max_payload).enumerate() {
                let seq = prep.first_seq.wrapping_add(index as u32);
                packets.push((
                    seq,
                    build_data_packet_with_window(
                        prep.remote_id,
                        seq,
                        prep.current_ack,
                        prep.recv_window,
                        chunk,
                    ),
                ));
            }
        }
        if self.send_idle() {
            self.congestion.on_transmit_start(Instant::now());
        }
        self.queue_for_send(packets, prep.remote_addr);
        Ok(Some(QueuedWrite {
            accepted,
            ack_rx: prep.ack_rx,
        }))
    }

    pub(crate) fn prepare_write(&mut self, data_len: usize) -> Result<WritePrep> {
        self.validate_write()?;
        if data_len > 0 {
            self.raw_bytes_written = self.raw_bytes_written.saturating_add(data_len as u64);
        }
        // When the firewall hook hasn't fired yet, remote_addr is not known.
        // Use the unspecified sentinel (0.0.0.0:0); the processor will update
        // queued packets once the hook fires and remote_addr is resolved.
        let remote_addr = self
            .remote_addr
            .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 0)));
        let remote_id = self.remote_id;

        let max_payload = self.max_payload();
        let chunk_count = if data_len == 0 {
            1
        } else {
            data_len.div_ceil(max_payload)
        };
        let first_seq = self.next_seq;
        let ack_threshold = first_seq.wrapping_add(chunk_count as u32);
        self.next_seq = ack_threshold;
        let current_ack = self.next_remote_seq;
        let recv_window = self.advertised_recv_window();

        let (ack_tx, ack_rx) = oneshot::channel();
        self.pending_writes.push(PendingWrite {
            ack_threshold,
            tx: Some(ack_tx),
        });

        Ok(WritePrep {
            remote_addr,
            remote_id,
            first_seq,
            current_ack,
            recv_window,
            ack_rx,
        })
    }

    pub(crate) fn prepare_end(&mut self) -> Result<WritePrep> {
        if !self.connected {
            return Err(UdxError::Io(std::io::Error::other("stream not connected")));
        }
        if self.ended {
            return Err(UdxError::Io(std::io::Error::other(
                "stream already shut down",
            )));
        }
        self.ended = true;
        self.udp.as_ref().ok_or(UdxError::StreamClosed)?;
        let remote_addr = self.remote_addr.ok_or(UdxError::StreamClosed)?;
        let remote_id = self.remote_id;

        let seq = self.next_seq;
        self.next_seq = seq.wrapping_add(1);
        let current_ack = self.next_remote_seq;
        let recv_window = self.advertised_recv_window();

        let (ack_tx, ack_rx) = oneshot::channel();
        self.pending_writes.push(PendingWrite {
            ack_threshold: seq.wrapping_add(1),
            tx: Some(ack_tx),
        });

        Ok(WritePrep {
            remote_addr,
            remote_id,
            first_seq: seq,
            current_ack,
            recv_window,
            ack_rx,
        })
    }

    // ── Outgoing packet registration ─────────────────────────────────────────

    /// Store a sent packet in the outgoing buffer for potential retransmission.
    pub(crate) fn register_sent(&mut self, seq: u32, packet: Vec<u8>, is_mtu_probe: bool) {
        let now = Instant::now();
        let inflight = self.inflight();
        let rate_info = self.congestion.on_packet_sent(seq, inflight, now);
        tracing::trace!(
            seq,
            is_mtu_probe,
            "register_sent: packet placed in outgoing"
        );
        self.outgoing.insert(
            seq,
            SentPacket {
                packet,
                time_sent: now,
                retransmit_count: 0,
                sacked: false,
                is_mtu_probe,
                lost: false,
                rate_info: Some(rate_info),
            },
        );
    }

    pub(crate) fn inflight(&self) -> u32 {
        self.outgoing
            .values()
            .filter(|p| !p.sacked && !p.lost)
            .count() as u32
    }

    pub(crate) fn queue_for_send(&mut self, packets: Vec<(u32, Vec<u8>)>, remote_addr: SocketAddr) {
        let count = packets.len();
        for (seq, packet) in packets {
            self.send_buffer_bytes = self.send_buffer_bytes.saturating_add(packet.len());
            self.send_queue.push_back(QueuedPacket {
                packet,
                seq,
                remote_addr,
            });
        }
        tracing::trace!(
            count,
            queue_len = self.send_queue.len(),
            "queue_for_send: packets staged"
        );
        if let Some(ref tx) = self.notify_tx {
            let _ = tx.send(StreamNotify::DataQueued);
        }
    }

    pub(crate) fn send_idle(&self) -> bool {
        self.outgoing.is_empty() && self.send_queue.is_empty()
    }

    // ── RTT estimation (Jacobson/Karels) ─────────────────────────────────────

    /// Update the RTT estimator with a new sample.
    ///
    /// Uses standard constants matching C libudx:
    ///   α = 1/8 (SRTT smoothing)
    ///   β = 1/4 (RTTVAR smoothing)
    ///   K = 4   (RTO multiplier for RTTVAR)
    ///   G = 1000ms (minimum RTO granularity)
    fn update_rtt(&mut self, rtt_ms: u32) {
        let rtt = rtt_ms.min(MAX_RTT_MS);
        if self.srtt == 0 {
            // First sample
            self.srtt = rtt;
            self.rttvar = rtt / 2;
        } else {
            let delta = self.srtt.abs_diff(rtt);
            // RTTVAR <- (3/4) * RTTVAR + (1/4) * |SRTT - R|
            self.rttvar = (3 * self.rttvar + delta) / 4;
            // SRTT <- (7/8) * SRTT + (1/8) * R
            self.srtt = (7 * self.srtt + rtt) / 8;
        }
        // RTO <- SRTT + max(G, K * RTTVAR) where K=4, G=1000ms
        self.rto = (self.srtt + 4 * self.rttvar).clamp(1_000, MAX_RTO_MS);
    }

    // ── ACK processing ───────────────────────────────────────────────────────

    /// Process a cumulative ACK from the remote peer.
    ///
    /// Removes ACKed packets from the outgoing buffer, measures RTT from the
    /// earliest non-retransmitted packet, resets the RTO timeout counter, and
    /// returns completed write senders plus rate info for congestion control.
    ///
    /// Congestion control is NOT called here — the caller must combine this
    /// rate info with SACK rate info and loss count, then call `congestion.on_ack`.
    fn on_cumulative_ack(&mut self, ack: u32) -> (WriteSenders, AckedRateInfo) {
        if !seq_after(ack, self.remote_acked) {
            return (Vec::new(), Vec::new());
        }

        self.remote_acked = ack;

        let mut rtt_measured = false;
        let mut acked_any = false;
        let mut acked_rate_info = Vec::new();
        let acked_seqs: Vec<u32> = self
            .outgoing
            .keys()
            .copied()
            .filter(|&seq| seq_after(ack, seq))
            .collect();
        for seq in acked_seqs {
            let Some(pkt) = self.outgoing.remove(&seq) else {
                continue;
            };
            acked_any = true;
            if pkt.sacked {
                self.sacks = self.sacks.saturating_sub(1);
            } else {
                self.update_rack_sample(seq, &pkt);
            }
            self.send_buffer_bytes = self.send_buffer_bytes.saturating_sub(pkt.packet.len());
            if !rtt_measured && pkt.retransmit_count == 0 {
                let elapsed =
                    u32::try_from(pkt.time_sent.elapsed().as_millis()).unwrap_or(u32::MAX);
                self.update_rtt(elapsed);
                rtt_measured = true;
            }
            if let Some(ref info) = pkt.rate_info {
                acked_rate_info.push((seq, *info, pkt.time_sent));
            }
            if pkt.is_mtu_probe && self.mtu_state == MtuState::Search {
                self.on_mtu_probe_acked();
            }
        }

        // Current libudx enters PMTU search only after a real packet has been
        // acknowledged. The first flight therefore remains at MTU_BASE.
        if acked_any && self.mtu_state == MtuState::Base {
            self.mtu_state = MtuState::Search;
            self.mtu_probe_wanted = true;
        }

        if self.send_buffer_bytes < MAX_SEND_BUFFER_BYTES
            && let Some(waker) = self.write_waker.take()
        {
            waker.wake();
        }

        // Successful ACK resets timeout counter
        self.rto_timeouts = 0;
        if self.tlp_in_flight
            && (ack == self.tlp_end_seq || seq_after(ack, self.tlp_end_seq))
            && (!self.tlp_is_retrans || seq_after(ack, self.tlp_end_seq))
        {
            self.tlp_in_flight = false;
        }
        self.ack_notify.notify_one();
        self.write_capacity_changed.notify_waiters();

        // Complete pending writes whose ACK threshold has been reached in
        // serial-number order.
        let mut completed = Vec::new();
        self.pending_writes.retain_mut(|pw| {
            if pw.ack_threshold == ack || seq_after(ack, pw.ack_threshold) {
                completed.push(pw.tx.take());
                false
            } else {
                true
            }
        });
        (completed, acked_rate_info)
    }

    /// Apply a peer receive-window advertisement unless it is stale relative
    /// to the last accepted packet/ACK pair. This mirrors C libudx's
    /// `send_wl1`/`send_wl2` checks.
    fn update_send_window(&mut self, seq: u32, ack: u32, recv_window: u32) {
        let ack_at_or_after_remote = ack == self.remote_acked || seq_after(ack, self.remote_acked);
        let newer_window_packet = seq_after(seq, self.send_wl1)
            || (seq == self.send_wl1 && (ack == self.send_wl2 || seq_after(ack, self.send_wl2)));
        if ack_at_or_after_remote && newer_window_packet {
            self.send_rwnd = recv_window;
            self.send_wl1 = seq;
            self.send_wl2 = ack;
        }
    }

    // ── SACK processing ──────────────────────────────────────────────────────

    /// Process SACK ranges from the remote peer. Marks selectively acknowledged
    /// packets and returns rate info from newly sacked packets for congestion control.
    fn on_sack(&mut self, ranges: &[SackRange]) -> AckedRateInfo {
        let mut sack_rate_info = Vec::new();
        let mut rtt_sample = None;
        // Match current C libudx's `udx_sack_is_valid`: malformed or
        // out-of-window blocks are ignored individually. In particular, do
        // not let a wrapped/reversed range mark most of the sequence space as
        // acknowledged.
        let valid_ranges: Vec<&SackRange> = ranges
            .iter()
            .filter(|range| {
                !seq_after(range.end, self.next_seq)
                    && seq_after(range.end, range.start)
                    && seq_after(self.next_seq, range.start)
                    && !seq_after(self.remote_acked, range.start)
            })
            .collect();
        let newly_sacked: Vec<u32> = self
            .outgoing
            .iter()
            .filter(|&(&seq, pkt)| {
                !pkt.sacked
                    && valid_ranges
                        .iter()
                        .any(|range| seq_in_range(seq, range.start, range.end))
            })
            .map(|(&seq, _)| seq)
            .collect();
        for seq in newly_sacked {
            let Some(mut pkt) = self.outgoing.remove(&seq) else {
                continue;
            };
            self.update_rack_sample(seq, &pkt);
            self.sacks = self.sacks.saturating_add(1);
            pkt.sacked = true;
            if rtt_sample.is_none() && pkt.retransmit_count == 0 {
                rtt_sample =
                    Some(u32::try_from(pkt.time_sent.elapsed().as_millis()).unwrap_or(u32::MAX));
            }
            if let Some(ref info) = pkt.rate_info {
                sack_rate_info.push((seq, *info, pkt.time_sent));
            }
            self.outgoing.insert(seq, pkt);
        }
        if let Some(rtt_ms) = rtt_sample {
            self.update_rtt(rtt_ms);
        }
        sack_rate_info
    }

    // ── Loss detection ───────────────────────────────────────────────────────

    fn update_rack_sample(&mut self, seq: u32, pkt: &SentPacket) {
        let rtt = u32::try_from(pkt.time_sent.elapsed().as_millis()).unwrap_or(u32::MAX);
        if pkt.retransmit_count == 0 {
            let now = Instant::now();
            self.rtt_min_samples.push_back((now, rtt));
            while self
                .rtt_min_samples
                .front()
                .is_some_and(|(sampled_at, _)| now.duration_since(*sampled_at) > RTT_MIN_WINDOW)
            {
                self.rtt_min_samples.pop_front();
            }
            self.rtt_min = self
                .rtt_min_samples
                .iter()
                .map(|(_, sample)| *sample)
                .min()
                .unwrap_or(rtt);
            self.tlp_permitted = true;
        }
        if pkt.retransmit_count == 0 || rtt >= self.rtt_min {
            self.rack_rtt = rtt;
            let next = seq.wrapping_add(1);
            let newer = self.rack_time_sent.is_none_or(|sent| {
                pkt.time_sent > sent
                    || (pkt.time_sent == sent && seq_after(next, self.rack_next_seq))
            });
            if newer {
                self.rack_time_sent = Some(pkt.time_sent);
                self.rack_next_seq = next;
            }
        }
        let next = seq.wrapping_add(1);
        if seq_after(next, self.rack_fack) {
            self.rack_fack = next;
        } else if next != self.rack_fack && pkt.retransmit_count == 0 {
            self.reordering_seen = true;
        }
    }

    fn rack_reo_window(&self) -> u32 {
        if !self.reordering_seen && (self.congestion.ca_state != CaState::Open || self.sacks >= 3) {
            return 0;
        }
        (self.rtt_min / 4).min(self.srtt)
    }

    /// RFC 8985 RACK loss detection. Returns newly lost packets and the delay
    /// until the next packet becomes eligible for loss marking.
    fn detect_losses(&mut self) -> (u32, Option<Duration>) {
        let Some(rack_time_sent) = self.rack_time_sent else {
            return (0, None);
        };
        let now = Instant::now();
        let threshold = Duration::from_millis(u64::from(
            self.rack_rtt.saturating_add(self.rack_reo_window()),
        ));
        let lost_seqs: Vec<u32> = self
            .outgoing
            .iter()
            .filter(|&(&seq, pkt)| {
                !pkt.sacked
                    && !pkt.lost
                    && (pkt.time_sent < rack_time_sent
                        || (pkt.time_sent == rack_time_sent
                            && seq_after(self.rack_next_seq, seq.wrapping_add(1))))
                    && now.saturating_duration_since(pkt.time_sent) >= threshold
            })
            .map(|(&seq, _)| seq)
            .collect();

        let next_timeout = self
            .outgoing
            .iter()
            .filter(|&(&seq, pkt)| {
                !pkt.sacked
                    && !pkt.lost
                    && (pkt.time_sent < rack_time_sent
                        || (pkt.time_sent == rack_time_sent
                            && seq_after(self.rack_next_seq, seq.wrapping_add(1))))
            })
            .filter_map(|(_, pkt)| {
                threshold.checked_sub(now.saturating_duration_since(pkt.time_sent))
            })
            .filter(|remaining| !remaining.is_zero())
            .max();

        for &seq in &lost_seqs {
            if let Some(pkt) = self.outgoing.get_mut(&seq) {
                pkt.lost = true;
            }
        }

        let was_open = self.congestion.ca_state == CaState::Open;

        for &seq in &lost_seqs {
            self.congestion.on_packet_lost(seq);
        }

        // Record the recovery boundary: when all packets up to high_seq
        // are ACK'd, we can exit Recovery → Open.
        if was_open && self.congestion.ca_state == CaState::Recovery {
            self.fast_recovery_count = self.fast_recovery_count.saturating_add(1);
            if let Some(max_seq) = self
                .outgoing
                .keys()
                .copied()
                .max_by_key(|&seq| seq.wrapping_sub(self.remote_acked))
            {
                self.congestion.high_seq = max_seq;
            }
        }

        (lost_seqs.len() as u32, next_timeout)
    }

    // ── Receive buffering ────────────────────────────────────────────────────

    /// Handle an incoming DATA or END packet.
    ///
    /// In-order packets are delivered immediately. Out-of-order packets are
    /// buffered. When gaps are filled, consecutive buffered packets are drained
    /// and delivered in order. Returns events to deliver to the application.
    ///
    /// A single packet may carry both FLAG_DATA and FLAG_END (C libudx combines
    /// the last data chunk with the end marker). In that case two events are
    /// produced: Data followed by End.
    fn receive_data(&mut self, seq: u32, payload: Vec<u8>, flags: u8) -> Vec<StreamEvent> {
        let mut events = Vec::new();

        if seq_after(seq, self.next_remote_seq)
            && seq.wrapping_sub(self.next_remote_seq) >= MAX_RECV_WINDOW_PACKETS
        {
            return events;
        }

        if seq == self.next_remote_seq {
            // In-order: deliver directly. Count only first delivery, not
            // retransmitted/duplicate packets, matching stream raw-byte
            // accounting used by Hyperswarm duplicate arbitration.
            if flags & FLAG_DATA != 0 && !payload.is_empty() {
                self.raw_bytes_read = self.raw_bytes_read.saturating_add(payload.len() as u64);
                self.recv_app_bytes = self.recv_app_bytes.saturating_add(payload.len());
            }
            push_events(&mut events, payload, flags);
            self.next_remote_seq = seq.wrapping_add(1);

            // Drain consecutive buffered packets
            while let Some(recvd) = self.recv_buf.remove(&self.next_remote_seq) {
                if recvd.flags & FLAG_DATA != 0 && !recvd.payload.is_empty() {
                    self.recv_out_of_order_bytes = self
                        .recv_out_of_order_bytes
                        .saturating_sub(recvd.payload.len());
                    self.raw_bytes_read = self
                        .raw_bytes_read
                        .saturating_add(recvd.payload.len() as u64);
                    self.recv_app_bytes = self.recv_app_bytes.saturating_add(recvd.payload.len());
                }
                push_events(&mut events, recvd.payload, recvd.flags);
                self.next_remote_seq = self.next_remote_seq.wrapping_add(1);
            }
        } else if seq_after(seq, self.next_remote_seq) {
            // Out-of-order: buffer for later delivery
            if let std::collections::btree_map::Entry::Vacant(entry) = self.recv_buf.entry(seq) {
                if flags & FLAG_DATA != 0 && !payload.is_empty() {
                    // Only data retained inside UDX consumes the transport
                    // receive window. Reject peers that ignore the advertised
                    // window instead of allowing the reorder buffer to grow
                    // without bound.
                    if self
                        .recv_out_of_order_bytes
                        .checked_add(payload.len())
                        .is_none_or(|total| total > DEFAULT_RWND as usize)
                    {
                        return events;
                    }
                    self.recv_out_of_order_bytes =
                        self.recv_out_of_order_bytes.saturating_add(payload.len());
                }
                entry.insert(RecvdPacket { payload, flags });
            }
        }

        events
    }

    // ── SACK generation ──────────────────────────────────────────────────────

    /// Compute SACK ranges from the out-of-order receive buffer.
    /// Returns contiguous ranges of received sequence numbers that are
    /// beyond the cumulative ACK point.
    fn sack_ranges(&self) -> Vec<SackRange> {
        if self.recv_buf.is_empty() {
            return Vec::new();
        }

        let mut ranges = Vec::new();
        let mut seqs: Vec<u32> = self.recv_buf.keys().copied().collect();
        seqs.sort_unstable_by_key(|seq| seq.wrapping_sub(self.next_remote_seq));
        let mut iter = seqs.into_iter();

        if let Some(first) = iter.next() {
            let mut start = first;
            let mut end = first.wrapping_add(1);

            for seq in iter {
                if seq == end {
                    // Extend current range
                    end = seq.wrapping_add(1);
                } else {
                    // Gap found: close current range, start new one
                    ranges.push(SackRange { start, end });
                    if ranges.len() >= MAX_SACK_RANGES {
                        return ranges;
                    }
                    start = seq;
                    end = seq.wrapping_add(1);
                }
            }
            ranges.push(SackRange { start, end });
        }
        ranges
    }

    // ── Retransmission ───────────────────────────────────────────────────────

    /// Collect packets that need retransmission (not SACKed, still in outgoing).
    /// Updates retransmit_count and time_sent for each retransmitted packet.
    /// For MTU probes: strips padding, marks failure, and may transition to SearchComplete.
    fn packets_to_retransmit(&mut self) -> Vec<Vec<u8>> {
        let now = Instant::now();
        let ack = self.next_remote_seq;
        let recv_window = self.advertised_recv_window();
        let mut retransmits = Vec::new();
        let mut probe_failed = false;
        for pkt in self.outgoing.values_mut() {
            if !pkt.sacked {
                if pkt.is_mtu_probe {
                    strip_probe_padding(&mut pkt.packet);
                    pkt.is_mtu_probe = false;
                    probe_failed = true;
                }
                refresh_piggyback_header(&mut pkt.packet, ack, recv_window);
                retransmits.push(pkt.packet.clone());
                pkt.retransmit_count += 1;
                pkt.time_sent = now;
            }
        }
        if probe_failed {
            self.mtu_probe_count += 1;
            tracing::debug!(
                failures = self.mtu_probe_count,
                max = MTU_MAX_PROBES,
                "mtu: probe failed (retransmit)"
            );
            if self.mtu_probe_count >= MTU_MAX_PROBES {
                self.mtu_state = MtuState::SearchComplete;
                self.mtu_probe_wanted = false;
            } else {
                self.mtu_probe_wanted = true;
            }
        }
        self.retransmit_count = self
            .retransmit_count
            .saturating_add(retransmits.len() as u64);
        retransmits
    }

    /// Fast retransmit: collect only packets marked as lost (SACK-detected).
    fn fast_retransmit(&mut self) -> Vec<Vec<u8>> {
        let now = Instant::now();
        let ack = self.next_remote_seq;
        let recv_window = self.advertised_recv_window();
        let mut retransmits = Vec::new();
        let mut probe_failed = false;
        for pkt in self.outgoing.values_mut() {
            if pkt.lost && !pkt.sacked {
                if pkt.is_mtu_probe {
                    strip_probe_padding(&mut pkt.packet);
                    pkt.is_mtu_probe = false;
                    probe_failed = true;
                }
                refresh_piggyback_header(&mut pkt.packet, ack, recv_window);
                retransmits.push(pkt.packet.clone());
                pkt.retransmit_count += 1;
                pkt.time_sent = now;
                pkt.lost = false;
            }
        }
        if probe_failed {
            self.mtu_probe_count += 1;
            tracing::debug!(
                failures = self.mtu_probe_count,
                max = MTU_MAX_PROBES,
                "mtu: probe failed (fast retransmit)"
            );
            if self.mtu_probe_count >= MTU_MAX_PROBES {
                self.mtu_state = MtuState::SearchComplete;
                self.mtu_probe_wanted = false;
            } else {
                self.mtu_probe_wanted = true;
            }
        }
        self.retransmit_count = self
            .retransmit_count
            .saturating_add(retransmits.len() as u64);
        retransmits
    }

    /// Retransmit the newest outstanding packet as an RFC 8985 tail-loss
    /// probe. C libudx prefers unsent application data, but all Rust writes are
    /// packetized before reaching the processor, so the newest outstanding
    /// packet is the equivalent choice here.
    fn tail_loss_probe(&mut self) -> Option<Vec<u8>> {
        if self.tlp_in_flight || !self.tlp_permitted {
            return None;
        }
        let seq = self
            .outgoing
            .iter()
            .filter(|(_, pkt)| !pkt.sacked && !pkt.lost)
            .map(|(&seq, _)| seq)
            .max_by_key(|&seq| seq.wrapping_sub(self.remote_acked))?;
        let ack = self.next_remote_seq;
        let recv_window = self.advertised_recv_window();
        let pkt = self.outgoing.get_mut(&seq)?;
        refresh_piggyback_header(&mut pkt.packet, ack, recv_window);
        pkt.retransmit_count = pkt.retransmit_count.saturating_add(1);
        self.retransmit_count = self.retransmit_count.saturating_add(1);
        pkt.time_sent = Instant::now();
        self.tlp_is_retrans = true;
        self.tlp_in_flight = true;
        self.tlp_end_seq = seq;
        self.tlp_permitted = false;
        Some(pkt.packet.clone())
    }
}

/// Strip MTU probe padding from a packet: remove zero bytes between header and payload,
/// reset data_offset to 0.
fn strip_probe_padding(packet: &mut Vec<u8>) {
    if packet.len() < HEADER_SIZE {
        return;
    }
    let data_offset = packet[3] as usize;
    if data_offset == 0 {
        return;
    }
    let payload_start = HEADER_SIZE + data_offset;
    if payload_start <= packet.len() {
        let payload = packet[payload_start..].to_vec();
        packet.truncate(HEADER_SIZE);
        packet.extend_from_slice(&payload);
    }
    packet[3] = 0;
}

/// Refresh the acknowledgement and advertised receive-window fields carried
/// by an already-built reliable packet. Queued and retransmitted packets can
/// sit around while new data arrives from the peer or the application drains
/// its read buffer, so retaining the header values from write preparation can
/// advertise stale flow-control state for an entire RTO cycle.
fn refresh_piggyback_header(packet: &mut [u8], ack: u32, recv_window: u32) {
    if packet.len() < HEADER_SIZE {
        return;
    }
    packet[8..12].copy_from_slice(&recv_window.to_le_bytes());
    packet[16..20].copy_from_slice(&ack.to_le_bytes());
}

/// Push stream events for a received packet. When both FLAG_DATA and FLAG_END
/// are set (combined packet), pushes Data then End.
fn push_events(events: &mut Vec<StreamEvent>, payload: Vec<u8>, flags: u8) {
    let has_data = flags & FLAG_DATA != 0;
    let has_end = flags & FLAG_END != 0;

    if has_data && !payload.is_empty() {
        events.push(StreamEvent::Data(payload));
    } else if has_data {
        // Empty data packet (e.g., keepalive DATA) — skip
    } else if !has_end {
        // Neither DATA nor END — shouldn't happen, but guard
        return;
    }

    if has_end {
        events.push(StreamEvent::End);
    }
}

// ── WritePrep ────────────────────────────────────────────────────────────────

pub(crate) struct WritePrep {
    pub remote_addr: SocketAddr,
    pub remote_id: u32,
    pub first_seq: u32,
    pub current_ack: u32,
    pub recv_window: u32,
    pub ack_rx: oneshot::Receiver<Result<()>>,
}

pub(crate) struct QueuedWrite {
    pub accepted: usize,
    pub ack_rx: oneshot::Receiver<Result<()>>,
}

// ── UdxStream ────────────────────────────────────────────────────────────────

/// Point-in-time transport/congestion statistics corresponding to the public
/// observability fields exposed by `udx-native` streams.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UdxStreamStats {
    pub mtu: usize,
    pub rtt: u32,
    pub cwnd: u32,
    pub inflight: u32,
    pub rto_count: u32,
    pub retransmits: u64,
    pub fast_recoveries: u64,
    pub bbr_state: u8,
    /// BBR bottleneck-bandwidth estimate in payload bytes per second, matching
    /// `udx-native`'s `bbrBandwidth` getter.
    pub bbr_bandwidth: f64,
    /// Full UDX datagram bytes transmitted by this stream, including headers,
    /// control packets, and retransmissions.
    pub bytes_transmitted: u64,
    /// UDX datagrams transmitted by this stream.
    pub packets_transmitted: u64,
    /// Full UDX datagram bytes received for this stream.
    pub bytes_received: u64,
    /// UDX datagrams received for this stream.
    pub packets_received: u64,
    /// Application bytes accepted for ordered transmission.
    pub raw_bytes_written: u64,
    /// Application bytes delivered through ordered reads.
    pub raw_bytes_read: u64,
}

/// A reliable, ordered, bidirectional byte stream over UDP.
///
/// Implements the UDX protocol with BBR congestion control, SACK-based
/// recovery, and RTT-driven retransmission. Multiple streams can share
/// a single [`super::socket::UdxSocket`] via stream ID multiplexing.
pub struct UdxStream {
    local_id: u32,
    framed: bool,
    pub(crate) inner: Arc<Mutex<StreamInner>>,
    processor: Mutex<Option<tokio::task::JoinHandle<()>>>,
    incoming_tx: Option<mpsc::Sender<IncomingPacket>>,
    registration: Arc<StreamRegistration>,
    incoming_rx: Mutex<Option<mpsc::Receiver<IncomingPacket>>>,
    pub(crate) read_rx: Option<mpsc::Receiver<StreamEvent>>,
    message_rx: Option<mpsc::Receiver<Vec<u8>>>,
    close_rx: Option<oneshot::Receiver<()>>,
    write_lock: tokio::sync::Mutex<()>,
}

pub(crate) fn stream_stats(inner: &StreamInner) -> UdxStreamStats {
    let (bytes_transmitted, packets_transmitted, bytes_received, packets_received) =
        inner.traffic.snapshot();
    UdxStreamStats {
        mtu: inner.mtu,
        rtt: inner.srtt,
        cwnd: inner.congestion.cwnd,
        inflight: inner.inflight(),
        rto_count: inner.rto_timeouts,
        retransmits: inner.retransmit_count,
        fast_recoveries: inner.fast_recovery_count,
        bbr_state: inner.congestion.bbr_state(),
        bbr_bandwidth: inner.congestion.bbr_bandwidth(),
        bytes_transmitted,
        packets_transmitted,
        bytes_received,
        packets_received,
        raw_bytes_written: inner.raw_bytes_written,
        raw_bytes_read: inner.raw_bytes_read,
    }
}

pub(crate) fn stream_socket_sender(
    inner: &Arc<Mutex<StreamInner>>,
    socket: &super::socket::UdxSocket,
) -> Result<super::socket::SocketSender> {
    let counters = inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .traffic
        .clone();
    let sender = socket.sender()?;
    #[cfg(windows)]
    let sender = sender.admit_reliable()?;
    Ok(sender.with_stream_counters(counters))
}

impl UdxStream {
    pub(crate) fn new(local_id: u32) -> Self {
        let (read_tx, read_rx) = mpsc::channel(MAX_APP_READ_EVENTS);
        let (message_tx, message_rx) = mpsc::channel(MAX_MESSAGE_EVENTS);
        let (close_tx, close_rx) = oneshot::channel();
        let (close_watch_tx, _) = watch::channel(false);
        let (incoming_tx, incoming_rx) = mpsc::channel(super::socket::MAX_STREAM_INGRESS_BACKLOG);

        let registration = Arc::new(StreamRegistration::new(local_id, incoming_tx.clone()));
        let inner = StreamInner {
            remote_id: 0,
            remote_addr: None,
            connected: false,
            ended: false,
            next_seq: 0,
            pending_writes: Vec::new(),
            outgoing: BTreeMap::new(),
            next_remote_seq: 0,
            remote_acked: 0,
            recv_buf: BTreeMap::new(),
            recv_out_of_order_bytes: 0,
            recv_app_bytes: 0,
            window_update_pending: false,
            raw_bytes_written: 0,
            raw_bytes_read: 0,
            traffic: Arc::new(StreamTrafficCounters::default()),
            srtt: 0,
            rttvar: 0,
            rto: INITIAL_RTO_MS,
            rto_timeouts: 0,
            retransmit_count: 0,
            fast_recovery_count: 0,
            rtt_min: u32::MAX,
            rtt_min_samples: VecDeque::new(),
            rack_rtt: 0,
            rack_time_sent: None,
            rack_next_seq: 0,
            rack_fack: 0,
            reordering_seen: false,
            sacks: 0,
            tlp_permitted: false,
            tlp_in_flight: false,
            tlp_is_retrans: false,
            tlp_end_seq: 0,
            send_rwnd: DEFAULT_RWND,
            send_wl1: 0,
            send_wl2: 0,
            mtu_state: MtuState::Base,
            mtu: MTU_BASE,
            mtu_probe_size: MTU_BASE,
            mtu_probe_count: 0,
            mtu_probe_wanted: false,
            mtu_max: MTU_MAX,
            route_ipv6: false,
            udp: None,
            candidate_route: None,
            reserved_proof_messages: false,
            next_route_generation: 1,
            route_revision: Some(0),
            read_tx,
            message_tx,
            close_tx: Some(close_tx),
            close_watch_tx,
            notify_tx: None,
            congestion: super::congestion::CongestionController::new(
                MAX_PAYLOAD as u32,
                INITIAL_RTO_MS,
            ),
            send_queue: VecDeque::new(),
            send_buffer_bytes: 0,
            write_waker: None,
            ack_notify: Arc::new(Notify::new()),
            write_capacity_changed: Arc::new(Notify::new()),
            relay_target: None,
            firewall_hook: None,
            firewall_socket: None,
        };

        Self {
            local_id,
            framed: false,
            inner: Arc::new(Mutex::new(inner)),
            processor: Mutex::new(None),
            incoming_tx: Some(incoming_tx),
            registration,
            incoming_rx: Mutex::new(Some(incoming_rx)),
            read_rx: Some(read_rx),
            message_rx: Some(message_rx),
            close_rx: Some(close_rx),
            write_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Return this stream's local UDX identifier.
    ///
    /// This matches the `id` property exposed by Node libudx streams and is
    /// useful when pairing auxiliary/raw streams over an already-established
    /// peer route.
    pub fn id(&self) -> u32 {
        self.local_id
    }

    /// Return current transport and congestion-control statistics.
    pub fn stats(&self) -> UdxStreamStats {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        stream_stats(&inner)
    }

    /// Current smoothed RTT in milliseconds.
    pub fn rtt(&self) -> u32 {
        self.stats().rtt
    }

    /// Current congestion window in packets.
    pub fn cwnd(&self) -> u32 {
        self.stats().cwnd
    }

    /// Current number of unacknowledged packets in flight.
    pub fn inflight(&self) -> u32 {
        self.stats().inflight
    }

    /// Select interactive versus framed/coalescing read behavior.
    ///
    /// This is the pure-Rust equivalent of `udx-native`'s `setInteractive`;
    /// it changes only application read framing and never the UDX wire format.
    pub fn set_interactive(&mut self, interactive: bool) {
        self.framed = !interactive;
    }

    /// Whether application reads are currently in interactive (unframed) mode.
    pub fn interactive(&self) -> bool {
        !self.framed
    }

    /// Enable or disable udx-native compatible framed read coalescing.
    ///
    /// Framed mode does not change bytes on the wire. When enabled before
    /// [`Self::into_async_stream`], the read adapter interprets the first
    /// three bytes of each frame as the little-endian payload length and
    /// waits for the full `3 + length` bytes before surfacing that frame,
    /// matching `udx-native`'s `createStream(..., { framed: true })` mode.
    pub fn set_framed(&mut self, framed: bool) {
        self.framed = framed;
    }

    /// Set the initial reliable send sequence number.
    ///
    /// This mirrors udx-native's `opts.seq`. It must be called before the
    /// stream has queued any reliable writes.
    pub fn set_seq(&self, seq: u32) -> Result<()> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.next_seq != 0 || !inner.outgoing.is_empty() || !inner.pending_writes.is_empty() {
            return Err(UdxError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "UDX stream sequence already in use",
            )));
        }
        inner.next_seq = seq;
        Ok(())
    }

    /// Return a cloneable control handle for this raw stream.
    ///
    /// This is the same control object exposed by [`UdxAsyncStream`] after
    /// conversion, and lets owners such as HyperDHT clear raw streams during
    /// suspend/destroy without consuming the application-facing stream.
    pub fn control(&self) -> super::async_stream::UdxStreamControl {
        super::async_stream::UdxStreamControl::from_parts(
            Arc::clone(&self.inner),
            Arc::clone(&self.registration),
        )
    }

    /// Create a one-shot handoff capability for this stream's active demux
    /// registration.
    ///
    /// The token is useful for passive holepunch listeners that must transfer
    /// an already-registered stream id to an established relayed stream. The
    /// eventual transfer succeeds only if this stream still owns the exact
    /// demux slot when the token is consumed.
    pub fn handoff_token(&self) -> Result<UdxStreamHandoff> {
        let expected_tx = self
            .incoming_tx
            .as_ref()
            .ok_or_else(|| UdxError::Io(std::io::Error::other("stream already consumed")))?
            .clone();
        let socket = self.registration.current_socket().ok_or_else(|| {
            UdxError::Io(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "UDX stream has no active demux registration",
            ))
        })?;
        let map = socket.streams_ref();
        let owns_slot = map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&self.local_id)
            .is_some_and(|registered| registered.same_channel(&expected_tx));
        if !owns_slot {
            return Err(UdxError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "UDX stream no longer owns its demux slot",
            )));
        }
        Ok(UdxStreamHandoff {
            socket,
            local_id: self.local_id,
            expected_tx,
        })
    }

    /// Consume this stream and return a tokio-compatible async I/O adapter.
    pub fn into_async_stream(mut self) -> super::async_stream::UdxAsyncStream {
        let processor = self
            .processor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        // Transfer registration ownership to the async adapter/control handle.
        // Leaving this marker populated would make UdxStream::drop unregister
        // the live processor immediately after this conversion returns.
        self.incoming_tx.take();
        let Some(read_rx) = self.read_rx.take() else {
            return super::async_stream::UdxAsyncStream::new(
                Arc::clone(&self.inner),
                Arc::clone(&self.registration),
                mpsc::channel(1).1,
                mpsc::channel(1).1,
                None,
                self.close_rx.take(),
                self.framed,
            );
        };
        let message_rx = self.message_rx.take().unwrap_or_else(|| mpsc::channel(1).1);
        let inner = Arc::clone(&self.inner);
        super::async_stream::UdxAsyncStream::new(
            inner,
            Arc::clone(&self.registration),
            read_rx,
            message_rx,
            processor,
            self.close_rx.take(),
            self.framed,
        )
    }

    /// Returns the current effective MTU (Maximum Transmission Unit) in bytes.
    pub fn effective_mtu(&self) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.mtu
    }

    /// Take the receiver that resolves when the stream processor exits.
    ///
    /// This is primarily useful for integrations that retain the raw
    /// `UdxStream` instead of converting it into [`super::async_stream::UdxAsyncStream`],
    /// such as packet-level relays. Returns `None` if already taken.
    pub fn take_close_receiver(&mut self) -> Option<oneshot::Receiver<()>> {
        self.close_rx.take()
    }

    /// Connect to a remote stream identified by `remote_id` at `remote_addr`.
    pub async fn connect(
        &self,
        socket: &super::socket::UdxSocket,
        remote_id: u32,
        remote_addr: SocketAddr,
    ) -> Result<()> {
        let udp = stream_socket_sender(&self.inner, socket)?;
        let (notify_tx, notify_rx) = mpsc::unbounded_channel();

        self.incoming_tx
            .as_ref()
            .ok_or_else(|| UdxError::Io(std::io::Error::other("stream already consumed")))?;
        let incoming_rx = self
            .incoming_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or_else(|| UdxError::Io(std::io::Error::other("processor already started")))?;

        if let Err(e) = self.registration.register(socket) {
            *self.incoming_rx.lock().unwrap_or_else(|p| p.into_inner()) = Some(incoming_rx);
            return Err(e);
        }

        {
            let route_ipv6 = udp.is_ipv6();
            let link_mtu = udp.link_mtu(remote_addr);
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.remote_id = remote_id;
            inner.remote_addr = Some(remote_addr);
            inner.advance_route_revision();
            inner.udp = Some(udp);
            inner.reset_mtu_for_route(route_ipv6, link_mtu);
            inner.connected = true;
            inner.notify_tx = Some(notify_tx);
        }

        let inner = Arc::clone(&self.inner);
        let registration = Arc::clone(&self.registration);
        let handle = tokio::spawn(async move {
            process_incoming(inner, &registration, incoming_rx, notify_rx).await;
            registration.unregister_all();
        });
        *self.processor.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);

        tracing::debug!(
            local_id = self.local_id,
            remote_id,
            ?remote_addr,
            "stream connected"
        );
        Ok(())
    }

    /// Queue `data` for reliable delivery.
    ///
    /// Completion means the bytes have been accepted into this stream's
    /// bounded local send buffer. It does not wait for remote acknowledgement,
    /// matching udx-native's write callback semantics. Use [`Self::flush`] when
    /// the caller needs an explicit remote-ACK barrier.
    pub async fn write(&self, data: &[u8]) -> Result<()> {
        let _write_guard = self.write_lock.lock().await;
        let mut offset = 0usize;
        let mut wrote_empty = false;
        while offset < data.len() || (data.is_empty() && !wrote_empty) {
            let action = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                match inner.try_queue_write(&data[offset..])? {
                    Some(queued) => Ok(queued),
                    None => Err(Arc::clone(&inner.ack_notify)),
                }
            };
            let queued = match action {
                Ok(queued) => queued,
                Err(notify) => {
                    notify.notified().await;
                    continue;
                }
            };
            // Remote-ACK completion belongs to flush, as before.
            drop(queued.ack_rx);
            offset += queued.accepted;
            wrote_empty = true;
        }
        Ok(())
    }

    /// Wait until every reliable byte queued before this call has been
    /// cumulatively acknowledged by the remote peer.
    pub async fn flush(&self) -> Result<()> {
        let _write_guard = self.write_lock.lock().await;
        let target = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.next_seq
        };

        loop {
            let notify = {
                let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if target == inner.remote_acked || seq_after(inner.remote_acked, target) {
                    return Ok(());
                }
                if !inner.connected || inner.is_closed() {
                    return Err(UdxError::StreamClosed);
                }
                Arc::clone(&inner.ack_notify)
            };
            notify.notified().await;
        }
    }

    /// Read the next message. Returns `None` on EOF or stream close.
    pub async fn read(&mut self) -> Result<Option<Vec<u8>>> {
        let rx = self.read_rx.as_mut().ok_or(UdxError::StreamClosed)?;
        match rx.recv().await {
            Some(StreamEvent::Data(d)) => {
                self.inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .app_consumed(d.len());
                Ok(Some(d))
            }
            Some(StreamEvent::End) => {
                self.read_rx = None;
                Ok(None)
            }
            None => {
                self.read_rx = None;
                Ok(None)
            }
        }
    }

    /// Send an unreliable stream-scoped UDX MESSAGE datagram.
    pub async fn send_message(&self, data: &[u8]) -> Result<()> {
        let (udp, remote_addr, remote_id, seq, recv_window, ack) = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !inner.connected {
                return Err(UdxError::StreamClosed);
            }
            if data.len() > MAX_MESSAGE_BYTES {
                return Err(UdxError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "UDX message exceeds maximum UDP payload",
                )));
            }
            (
                inner.udp.clone().ok_or(UdxError::StreamClosed)?,
                inner.remote_addr.ok_or(UdxError::StreamClosed)?,
                inner.remote_id,
                inner.next_seq,
                inner.advertised_recv_window(),
                inner.next_remote_seq,
            )
        };
        let packet = build_message_packet(remote_id, seq, ack, recv_window, data);
        udp.send_to(&packet, remote_addr).await?;
        Ok(())
    }

    /// Receive the next unreliable stream-scoped UDX MESSAGE datagram.
    pub async fn recv_message(&mut self) -> Result<Option<Vec<u8>>> {
        let Some(rx) = self.message_rx.as_mut() else {
            return Ok(None);
        };
        Ok(rx.recv().await)
    }

    /// Send a write-end (FIN) and wait for the remote peer to ACK it.
    pub async fn shutdown(&self) -> Result<()> {
        let _write_guard = self.write_lock.lock().await;
        loop {
            let notify = {
                let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if inner.write_capacity_payload() > 0 {
                    break;
                }
                if !inner.connected || inner.is_closed() {
                    return Err(UdxError::StreamClosed);
                }
                Arc::clone(&inner.ack_notify)
            };
            notify.notified().await;
        }
        let prep = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.prepare_end()?
        };

        let header = Header {
            type_flags: FLAG_END,
            data_offset: 0,
            remote_id: prep.remote_id,
            recv_window: prep.recv_window,
            seq: prep.first_seq,
            ack: prep.current_ack,
        };
        let packet = header.encode();

        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.queue_for_send(vec![(prep.first_seq, packet.to_vec())], prep.remote_addr);
        }

        prep.ack_rx.await.map_err(|_| UdxError::StreamClosed)?
    }

    /// Set up packet-level relay forwarding to `destination`.
    ///
    /// Both streams must be on the same runtime. Relayed packets bypass
    /// congestion control — only the `remote_id` header field is rewritten.
    pub fn relay_to(&self, destination: &UdxStream) -> Result<()> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.relay_target = Some(Arc::clone(&destination.inner));
        tracing::debug!("relay_to configured");
        Ok(())
    }

    /// Register a single-fire firewall hook for deferred 4-tuple commitment.
    ///
    /// The stream is registered with `socket` for demux immediately (so incoming
    /// packets addressed to `self.local_id` are routed here), but `connected`
    /// stays `false` until the hook fires.  On the first incoming packet the hook
    /// is called with `(socket, src_port, src_ip)`; if it returns `true` the
    /// stream adopts that source as its remote address and becomes connected,
    /// then processes the packet normally.  If it returns `false` the processor
    /// exits and the stream is permanently closed.
    ///
    /// `remote_id` is the remote stream's local ID (known from the noise handshake
    /// payload) and is required for correct ACK construction.
    ///
    // This hook is intentionally single-fire: it is only the initial route
    // admission gate. Live 4-tuple migration uses `begin_remote_change` (or a
    // handoff token), validates the candidate route without mutating reliable
    // state, then commits or rolls it back. That is the path HyperDHT uses for
    // relay-to-direct upgrades.
    pub fn set_firewall_hook<F>(
        &self,
        socket: &super::socket::UdxSocket,
        remote_id: u32,
        hook: F,
    ) -> Result<()>
    where
        F: FnOnce(&super::socket::UdxSocket, u16, std::net::IpAddr) -> bool + Send + 'static,
    {
        let udp = stream_socket_sender(&self.inner, socket)?;
        let (notify_tx, notify_rx) = mpsc::unbounded_channel();

        self.incoming_tx
            .as_ref()
            .ok_or_else(|| UdxError::Io(std::io::Error::other("stream already consumed")))?;
        let incoming_rx = self
            .incoming_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or_else(|| UdxError::Io(std::io::Error::other("processor already started")))?;

        if let Err(e) = self.registration.register(socket) {
            *self.incoming_rx.lock().unwrap_or_else(|p| p.into_inner()) = Some(incoming_rx);
            return Err(e);
        }

        {
            let route_ipv6 = udp.is_ipv6();
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.remote_id = remote_id;
            inner.advance_route_revision();
            inner.udp = Some(udp);
            inner.reset_mtu_for_route(route_ipv6, None);
            inner.notify_tx = Some(notify_tx);
            inner.firewall_hook = Some(Box::new(hook));
            inner.firewall_socket = Some(socket.clone());
        }

        let inner = Arc::clone(&self.inner);
        let registration = Arc::clone(&self.registration);
        let handle = tokio::spawn(async move {
            process_incoming(inner, &registration, incoming_rx, notify_rx).await;
            registration.unregister_all();
        });
        *self.processor.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);

        tracing::debug!(
            local_id = self.local_id,
            remote_id,
            "stream listening (firewall hook set)"
        );
        Ok(())
    }

    /// Destroy the stream, sending a DESTROY packet to the remote peer.
    pub async fn destroy(mut self) -> Result<()> {
        let destroy_info = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.connected {
                inner.udp.clone().zip(inner.remote_addr).map(|(udp, addr)| {
                    let header = Header {
                        type_flags: FLAG_DESTROY,
                        data_offset: 0,
                        remote_id: inner.remote_id,
                        recv_window: inner.advertised_recv_window(),
                        seq: inner.next_seq,
                        ack: inner.next_remote_seq,
                    };
                    (udp, addr, header)
                })
            } else {
                None
            }
        };

        if let Some((udp, addr, header)) = destroy_info {
            let _ = udp.send_to(&header.encode(), addr).await;
        }

        let processor_handle = self.processor.lock().ok().and_then(|mut g| g.take());
        if let Some(handle) = processor_handle {
            handle.abort();
            let _ = handle.await;
        }

        self.incoming_tx.take();

        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.terminate();
            if let Some(tx) = inner.close_tx.take() {
                let _ = tx.send(());
            }
            inner.close_watch_tx.send_replace(true);
        }

        self.registration.unregister_all();

        tracing::debug!(local_id = self.local_id, "stream destroyed");
        Ok(())
    }
}

impl Drop for UdxStream {
    fn drop(&mut self) {
        // Writes already reported as accepted remain owned by the processor
        // until they are acknowledged or the normal RTO failure path closes
        // the stream. This mirrors udx-native, where native write requests can
        // outlive the application-facing write callback.
        let mut processor_active = false;
        if let Ok(mut guard) = self.processor.lock()
            && guard.take().is_some()
        {
            processor_active = true;
            if let Ok(inner) = self.inner.lock()
                && let Some(ref tx) = inner.notify_tx
            {
                let _ = tx.send(StreamNotify::DropAfterDrain);
            }
        }

        // The processor owns deregistration while it is alive. Removing the
        // mapping here would race the processor's final DESTROY/cleanup. Only
        // clean up here when no processor was ever started (or ownership was
        // already moved).
        if !processor_active && self.incoming_tx.is_some() {
            self.registration.unregister_all();
        }
    }
}

// ── Processor task (reliability engine) ──────────────────────────────────────

async fn process_incoming(
    inner: Arc<Mutex<StreamInner>>,
    registration: &StreamRegistration,
    mut incoming_rx: mpsc::Receiver<IncomingPacket>,
    mut notify_rx: mpsc::UnboundedReceiver<StreamNotify>,
) {
    use tokio::time::{self, Duration, Instant as TokioInstant};

    // RTO timer starts far in the future (no data in flight initially).
    let rto_sleep = time::sleep(FAR_FUTURE);
    tokio::pin!(rto_sleep);
    let mut recovery_timer = RecoveryTimer::Rto;
    let mut next_rto_deadline = TokioInstant::now() + FAR_FUTURE;

    let pacing_sleep = time::sleep(FAR_FUTURE);
    tokio::pin!(pacing_sleep);

    let mut destroy_after_drain = false;

    let mut zero_window_probe =
        time::interval(Duration::from_millis(ZERO_WINDOW_PROBE_INTERVAL_MS));
    zero_window_probe.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    'processor: loop {
        if destroy_after_drain {
            let destroy_info = {
                let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                if guard.send_idle() {
                    let info = if guard.connected {
                        guard.udp.clone().zip(guard.remote_addr).map(|(udp, addr)| {
                            let header = Header {
                                type_flags: FLAG_DESTROY,
                                data_offset: 0,
                                remote_id: guard.remote_id,
                                recv_window: guard.advertised_recv_window(),
                                seq: guard.next_seq,
                                ack: guard.next_remote_seq,
                            };
                            (udp, addr, header)
                        })
                    } else {
                        None
                    };
                    guard.terminate();
                    Some(info)
                } else {
                    None
                }
            };
            if let Some(info) = destroy_info {
                if let Some((udp, addr, header)) = info {
                    let _ = udp.send_to(&header.encode(), addr).await;
                }
                break;
            }
        }

        tokio::select! {
            // ── Incoming packet processing ───────────────────────────
            packet = incoming_rx.recv() => {
                let Some(packet) = packet else { break };
                {
                    let guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.traffic.record_recv(packet.data.len());
                }

                // ── Header decode (early — defense in depth) ─────────
                // The socket-layer demux (`UdxSocket::ensure_recv_loop`) only
                // routes packets whose header magic+version pass `Header::decode`,
                // so reaching this point implies a well-formed UDX header. We
                // re-decode here regardless: it is cheap (a 20-byte parse), it
                // makes the firewall-hook gate immediately below independent of
                // the socket-layer contract, and it lets the gate inspect the
                // first packet's flag bits before committing the 4-tuple.
                let header = match Header::decode(&packet.data) {
                    Ok(h) => h,
                    Err(_) => continue,
                };
                // Once a stream has committed its remote 4-tuple, only that
                // peer may drive its reliability state. The socket demux is
                // keyed by the receiver-local stream id, which is not an
                // authentication token; accepting a matching id from another
                // UDP source would let it inject DATA/ACK/END/DESTROY frames.
                // Remote migration must be explicit (the Node implementation
                // uses changeRemote for that), not inferred from packet input.
                let standby = {
                    let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                    let expected = guard.connected.then(|| {
                        guard.udp.as_ref().zip(guard.remote_addr).map(|(udp, addr)| (udp.socket_id, addr))
                    }).flatten();
                    let source = (packet.socket_id, packet.addr);
                    if let Some(candidate) = guard.candidate_route.as_mut().filter(|candidate| {
                        (candidate.udp.socket_id, candidate.remote_addr) == source
                    }) {
                        if let Some(proof) = candidate.nonce.as_mut() {
                            // Consume candidate traffic here before any ACK, sequence, or
                            // unordered application processing. A wrong cookie cannot use up
                            // the attempt's sole receipt or wake its owner.
                            if let Some(body) = proof_message(&header, &packet.data)
                                && body[..16] == proof.cookie
                                && let Some(result) = proof.result.take()
                            {
                                let secret = body[16..].try_into().expect("exact nonce envelope size");
                                let _ = result.send(secret);
                            }
                            continue;
                        }
                        let active_source = expected == Some(source);
                        let empty_probe = header.type_flags == FLAG_MESSAGE
                            && header.data_offset == 0 && packet.data.len() == HEADER_SIZE;
                        // Ordinary traffic on the active tuple can continue during a
                        // redundant stage. A header-only MESSAGE has the probe wire form.
                        if !active_source || empty_probe {
                            // Take the observer under the same lock as the tuple match.
                            if header.has_flag(FLAG_MESSAGE)
                                && let Some(tx) = candidate.observed_tx.take()
                            {
                                let _ = tx.send(());
                            }
                            continue;
                        }
                    }
                    // A delayed/replayed proof must not surface as an application message
                    // after the candidate is promoted or cancelled. Legacy connections
                    // never reserve this envelope.
                    if guard.reserved_proof_messages && proof_message(&header, &packet.data).is_some() {
                        continue;
                    }
                    if expected.is_some_and(|active| active != source) {
                        // The standby carries ordered DATA/END and receives their ACKs on
                        // that same tuple. It cannot update primary congestion/ACK state,
                        // publish unordered messages, or terminate the primary transport.
                        if guard.relay_target.is_some() { continue; }
                        let reliable = header.has_flag(FLAG_DATA) || header.has_flag(FLAG_END);
                        let heartbeat = header.type_flags == FLAG_HEARTBEAT && packet.data.len() == HEADER_SIZE;
                        if !(heartbeat || (reliable && header.type_flags & !(FLAG_DATA | FLAG_END | FLAG_SACK) == 0))
                            || !has_valid_packet_layout(&header, packet.data.len()) {
                            continue;
                        }
                        let Some(path) = registration.standby_reply_path(source) else { continue };
                        Some(path)
                    } else {
                        None
                    }
                };

                // ── Firewall hook: single-fire initial 4-tuple commit ────
                // This gate handles only the first route. Live route changes
                // use the staged candidate path above (`begin_remote_change` /
                // handoff, probe, reciprocal confirmation, commit/rollback),
                // so reliable state is never mutated by an uncommitted route.
                {
                    let is_connected = inner.lock().unwrap_or_else(|e| e.into_inner()).connected;
                    if !is_connected {
                        let hook_and_socket = {
                            let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                            guard.firewall_hook.take().zip(guard.firewall_socket.take())
                        };
                        match hook_and_socket {
                            Some((hook, sock)) => {
                                if hook(&sock, packet.addr.port(), packet.addr.ip()) {
                                    let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                                    let link_mtu = guard.udp.as_ref().and_then(|udp| udp.link_mtu(packet.addr));
                                    let route_ipv6 = guard.route_ipv6;
                                    guard.reset_mtu_for_route(route_ipv6, link_mtu);
                                    guard.remote_addr = Some(packet.addr);
                                    guard.advance_route_revision();
                                    guard.connected = true;
                                    // Patch any packets queued before the hook fired
                                    // (they were staged with the 0.0.0.0:0 sentinel).
                                    let sentinel = SocketAddr::from(([0, 0, 0, 0], 0));
                                    for qp in &mut guard.send_queue {
                                        if qp.remote_addr == sentinel {
                                            qp.remote_addr = packet.addr;
                                        }
                                    }
                                    if let Some(ref tx) = guard.notify_tx {
                                        let _ = tx.send(StreamNotify::DataQueued);
                                    }
                                    tracing::debug!(addr = ?packet.addr, "firewall hook: accepted");
                                } else {
                                    tracing::debug!(addr = ?packet.addr, "firewall hook: rejected");
                                    break;
                                }
                            }
                            None => continue,
                        }
                    }
                }

                // ── Relay fast-path ──────────────────────────────
                //
                // Deliberately placed *after* the firewall-hook gate above,
                // not before it: a relay-bridged stream is typically wired
                // up with both `set_firewall_hook` (to learn its own real
                // 4-tuple from the first packet its owner sends) and
                // `relay_to` (to forward everything to its paired stream)
                // configured before any packets arrive. If this fast-path
                // ran first unconditionally, it would `continue` past the
                // firewall-hook gate on every packet forever — the hook
                // would never fire, `remote_addr`/`connected` would never
                // be set, and (since the *destination* stream in a pair has
                // the exact same problem simultaneously) neither side of a
                // relayed pairing could ever adopt its real address, so
                // nothing would ever forward (observed empirically: both
                // ends of a blind-relay pairing retransmitted until RTO
                // exhaustion with zero bytes ever bridged). Running the
                // hook gate first lets the triggering packet commit this
                // stream's 4-tuple, and *this same packet* still gets
                // relayed below rather than being absorbed into normal
                // (unread) stream processing.
                let relay_target = {
                    let guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.relay_target.clone()
                };
                let relay_info = relay_target.map(|target| {
                    let tgt = target.lock().unwrap_or_else(|e| e.into_inner());
                    (tgt.remote_id, tgt.remote_addr, tgt.udp.clone())
                });

                if let Some((dest_remote_id, dest_addr, dest_udp)) = relay_info {
                    let mut fwd = packet.data;
                    if fwd.len() >= 8 {
                        fwd[4..8].copy_from_slice(&dest_remote_id.to_le_bytes());
                    }
                    if let (Some(udp), Some(addr)) = (dest_udp, dest_addr) {
                        let _ = udp.send_to(&fwd, addr).await;
                    }
                    if fwd.len() > 2 && fwd[2] & FLAG_DESTROY != 0 {
                        tracing::debug!("relay: DESTROY received, closing relay stream");
                        let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(tx) = guard.close_tx.take() {
                            let _ = tx.send(());
                        }
                        guard.close_watch_tx.send_replace(true);
                        break;
                    }
                    continue;
                }

                tracing::trace!(
                    flags = header.type_flags,
                    seq = header.seq,
                    ack = header.ack,
                    data_offset = header.data_offset,
                    "process_incoming: received packet"
                );

                // Current C libudx treats heartbeat packets as probes: reply
                // with current receive state and do not process their ACK,
                // SACK, DATA, or control bits.
                if header.has_flag(FLAG_HEARTBEAT) {
                    let (udp, remote_addr, remote_id, seq, ack_val, recv_window) = {
                        let guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                        let (sender, addr, id) = guard.ack_route(standby.as_ref());
                        (
                            sender, addr, id,
                            guard.next_seq,
                            guard.next_remote_seq,
                            guard.advertised_recv_window(),
                        )
                    };
                    send_ack(
                        &udp,
                        remote_addr,
                        remote_id,
                        seq,
                        ack_val,
                        recv_window,
                        &[],
                    )
                    .await;
                    continue;
                }

                if !has_valid_packet_layout(&header, packet.data.len()) {
                    tracing::debug!(
                        len = packet.data.len(),
                        data_offset = header.data_offset,
                        flags = header.type_flags,
                        "dropping UDX packet with invalid extension layout"
                    );
                    continue;
                }

                // ── ACK + SACK processing ────────────────────────────
                // Every UDX header carries a cumulative ACK. ACK value zero is
                // meaningful after the 32-bit sequence space wraps, so it must
                // not be treated as "no ACK".
                let has_sack = header.has_flag(FLAG_SACK);

                // Decode SACK ranges from wire format (outside lock)
                let sack_ranges = if has_sack {
                    // Match libudx's extension parsing exactly. With a zero
                    // offset it scans the remaining packet for complete SACK
                    // blocks; a non-aligned trailing prefix byte is skipped
                    // as extension data rather than invalidating the packet.
                    let payload_len = packet.data.len() - HEADER_SIZE;
                    let data_offset = header.data_offset as usize;
                    let sack_len = if data_offset > 0 && data_offset < payload_len {
                        data_offset
                    } else {
                        payload_len
                    };
                    let aligned_sack_len = sack_len / 8 * 8;
                    decode_sack(
                        &packet.data[HEADER_SIZE..HEADER_SIZE + aligned_sack_len],
                    )
                    .ok()
                } else {
                    None
                };

                let (
                    completed,
                    outgoing_empty,
                    fast_retransmits,
                    udp_for_retransmit,
                    addr_for_retransmit,
                    ack_advanced,
                    rack_timeout,
                ) = {
                    let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                    // libudx ignores ACK state beyond the next sequence it
                    // could have sent. DATA in the same packet remains valid
                    // and is processed below.
                    if standby.is_none() && guard.send_rwnd == 0 && !seq_after(header.ack, guard.next_seq) {
                        registration.note_window_response();
                    }
                    if standby.is_some() || seq_after(header.ack, guard.next_seq) {
                        (
                            Vec::new(),
                            guard.outgoing.is_empty(),
                            Vec::new(),
                            guard.udp.clone(),
                            guard.remote_addr,
                            false,
                            None,
                        )
                    } else {
                        // RFC-style stale window-update protection used by
                        // C libudx. A reordered packet must not overwrite a
                        // newer receive-window advertisement.
                        guard.update_send_window(header.seq, header.ack, header.recv_window);

                        let ack_advanced = seq_after(header.ack, guard.remote_acked);
                        let (write_completions, mut acked_rate_info) =
                            guard.on_cumulative_ack(header.ack);

                        if let Some(ref ranges) = sack_ranges {
                            let sack_info = guard.on_sack(ranges);
                            acked_rate_info.extend(sack_info);
                        }

                        let (lost_count, rack_timeout) = guard.detect_losses();

                        if !acked_rate_info.is_empty() || lost_count > 0 {
                            let inflight = guard.inflight();
                            let now = Instant::now();
                            guard.congestion.on_ack(
                                &acked_rate_info,
                                lost_count,
                                inflight,
                                now,
                            );
                        }

                        let retransmits = guard.fast_retransmit();
                        let udp = guard.udp.clone();
                        let addr = guard.remote_addr;

                        let empty = guard.outgoing.is_empty();
                        (
                            write_completions,
                            empty,
                            retransmits,
                            udp,
                            addr,
                            ack_advanced,
                            rack_timeout,
                        )
                    }
                };

                // Notify completed writes (outside lock)
                for tx in completed.into_iter().flatten() {
                    let _ = tx.send(Ok(()));
                }

                // Fast retransmit lost packets (outside lock)
                if let (Some(udp), Some(addr)) = (udp_for_retransmit, addr_for_retransmit) {
                    for packet_bytes in fast_retransmits {
                        let _ = udp.send_to(&packet_bytes, addr).await;
                    }
                }

                // Only ACK progress or SACK feedback restarts the RTO clock.
                // Heartbeats/data packets carry an ACK field too, but a stale
                // ACK must not postpone retransmission forever.
                if ack_advanced || (standby.is_none() && has_sack) {
                    if outgoing_empty {
                        recovery_timer = RecoveryTimer::Rto;
                        next_rto_deadline = TokioInstant::now() + FAR_FUTURE;
                        rto_sleep.as_mut().reset(TokioInstant::now() + FAR_FUTURE);
                    } else if let Some(delay) = rack_timeout {
                        let rto = inner.lock().unwrap_or_else(|e| e.into_inner()).rto;
                        next_rto_deadline =
                            TokioInstant::now() + Duration::from_millis(u64::from(rto));
                        recovery_timer = RecoveryTimer::RackReo;
                        rto_sleep.as_mut().reset(TokioInstant::now() + delay);
                    } else {
                        let (rto, tlp) = {
                            let guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                            let rto = Duration::from_millis(u64::from(guard.rto));
                            let tlp = if ack_advanced
                                && guard.congestion.ca_state == CaState::Open
                                && guard.sacks == 0
                            {
                                let delay = if guard.srtt == 0 {
                                    Duration::from_millis(1_000)
                                } else {
                                    let extra = u64::from((guard.inflight() == 1) as u8) * 2;
                                    Duration::from_millis(u64::from(guard.srtt) * 2 + extra)
                                };
                                Some(delay.min(rto))
                            } else {
                                None
                            };
                            (rto, tlp)
                        };
                        next_rto_deadline = TokioInstant::now() + rto;
                        if let Some(delay) = tlp {
                            recovery_timer = RecoveryTimer::Tlp;
                            rto_sleep.as_mut().reset(TokioInstant::now() + delay);
                        } else {
                            recovery_timer = RecoveryTimer::Rto;
                            rto_sleep.as_mut().reset(next_rto_deadline);
                        }
                    }
                }

                {
                    let guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                    if !guard.send_queue.is_empty() {
                        drop(guard);
                        pacing_sleep.as_mut().reset(TokioInstant::now());
                    }
                }

                // ── DATA / END processing (unified — handles combined DATA+END packets) ──
                let is_data = header.has_flag(FLAG_DATA);
                let is_end = header.has_flag(FLAG_END);
                let destroy_is_causal = header.has_flag(FLAG_DESTROY) && {
                    let guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                    header.seq == guard.next_remote_seq
                        || seq_after(header.seq, guard.next_remote_seq)
                };
                if is_data || is_end {
                    let payload_start = header.payload_offset();
                    let payload = if payload_start <= packet.data.len() {
                        packet.data[payload_start..].to_vec()
                    } else {
                        Vec::new()
                    };
                    let recv_flags = (if is_data { FLAG_DATA } else { 0 })
                        | (if is_end { FLAG_END } else { 0 });

                    let (events, read_tx) = {
                        let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                        if standby.is_some() {
                            let source = (packet.socket_id, packet.addr);
                            let active = guard.udp.as_ref().zip(guard.remote_addr)
                                .map(|(udp, addr)| (udp.socket_id, addr));
                            if !guard.connected || (active != Some(source) && registration.standby_reply_path(source).is_none()) {
                                continue;
                            }
                        }
                        let events = guard.receive_data(header.seq, payload, recv_flags);
                        (events, guard.read_tx.clone())
                    };
                    for event in events {
                        if read_tx.send(event).await.is_err() {
                            break 'processor;
                        }
                    }
                    if destroy_is_causal {
                        break;
                    }
                    let (udp, remote_addr, remote_id, seq, ack_val, recv_window, sack_ranges) = {
                        let guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                        let (sender, addr, id) = guard.ack_route(standby.as_ref());
                        (
                            sender, addr, id,
                            guard.next_seq,
                            guard.next_remote_seq,
                            guard.advertised_recv_window(),
                            guard.sack_ranges(),
                        )
                    };
                    send_ack(
                        &udp,
                        remote_addr,
                        remote_id,
                        seq,
                        ack_val,
                        recv_window,
                        &sack_ranges,
                    ).await;
                }

                if header.has_flag(FLAG_MESSAGE) {
                    let payload_start = header.payload_offset();
                    let payload = &packet.data[payload_start..];
                    if payload.len() <= MAX_MESSAGE_BYTES {
                        let tx = inner
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .message_tx
                            .clone();
                        let _ = tx.try_send(payload.to_vec());
                    }
                }

                // ── DESTROY processing ───────────────────────────────
                if destroy_is_causal {
                    break;
                }

            }

            Some(notify) = notify_rx.recv() => {
                match notify {
                    StreamNotify::DataQueued => {
                        pacing_sleep.as_mut().reset(TokioInstant::now());
                        let probe = {
                            let guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                            if guard.connected
                                && guard.send_rwnd == 0
                                && guard.outgoing.is_empty()
                                && !guard.send_queue.is_empty()
                            {
                                Some((
                                    guard.udp.clone(),
                                    guard.remote_addr,
                                    guard.remote_id,
                                    guard.next_seq,
                                    guard.next_remote_seq,
                                    guard.advertised_recv_window(),
                                ))
                            } else {
                                None
                            }
                        };
                        if let Some((udp, addr, remote_id, seq, ack, recv_window)) = probe {
                            send_heartbeat(&udp, addr, remote_id, seq, ack, recv_window).await;
                        }
                    }
                    StreamNotify::WindowUpdate => {
                        let (udp, remote_addr, remote_id, seq, ack, recv_window, sacks) = {
                            let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                            guard.window_update_pending = false;
                            (
                                guard.udp.clone(),
                                guard.remote_addr,
                                guard.remote_id,
                                guard.next_seq,
                                guard.next_remote_seq,
                                guard.advertised_recv_window(),
                                guard.sack_ranges(),
                            )
                        };
                        send_ack(
                            &udp,
                            remote_addr,
                            remote_id,
                            seq,
                            ack,
                            recv_window,
                            &sacks,
                        )
                        .await;
                    }
                    StreamNotify::DropAfterDrain => {
                        destroy_after_drain = true;
                    }
                    StreamNotify::Destroy => {
                        let destroy_info = {
                            let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                            let destroy_info = if guard.connected {
                                guard.udp.clone().zip(guard.remote_addr).map(|(udp, addr)| {
                                    let header = Header {
                                        type_flags: FLAG_DESTROY,
                                        data_offset: 0,
                                        remote_id: guard.remote_id,
                                        recv_window: guard.advertised_recv_window(),
                                        seq: guard.next_seq,
                                        ack: guard.next_remote_seq,
                                    };
                                    (udp, addr, header)
                                })
                            } else {
                                None
                            };
                            guard.terminate();
                            destroy_info
                        };
                        if let Some((udp, addr, header)) = destroy_info {
                            let _ = udp.send_to(&header.encode(), addr).await;
                        }
                        break;
                    }
                }
            }

            _ = &mut pacing_sleep => {
                let (packets_to_send, should_arm_rto, new_rto_ms) = {
                    let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                    let mut batch: Vec<(Vec<u8>, SocketAddr)> = Vec::new();
                    let was_outgoing_empty = guard.outgoing.is_empty();

                    while !guard.send_queue.is_empty() {
                        let inflight = guard.inflight() + batch.len() as u32;
                        let queued_bytes = guard.send_queue.iter()
                            .map(|q| q.packet.len())
                            .sum::<usize>();
                        guard.congestion.check_app_limited(queued_bytes, inflight);

                        if !guard.congestion.can_send(inflight, guard.send_rwnd) {
                            break;
                        }

                        let Some(front) = guard.send_queue.front() else {
                            break;
                        };
                        let packet_len = front.packet.len() as u32;

                        let now = std::time::Instant::now();
                        let delay = guard.congestion.pacing_delay(packet_len, now);
                        if delay > std::time::Duration::ZERO {
                            pacing_sleep.as_mut().reset(TokioInstant::now() + delay);
                            break;
                        }

                        let Some(queued) = guard.send_queue.pop_front() else {
                            break;
                        };
                        let mut packet = queued.packet;

                        // DATA/END can remain queued behind congestion or a
                        // zero peer window. Refresh piggybacked ACK/window at
                        // the actual send point rather than advertising the
                        // state that happened to exist when write() queued it.
                        let current_ack = guard.next_remote_seq;
                        let current_recv_window = guard.advertised_recv_window();
                        refresh_piggyback_header(
                            &mut packet,
                            current_ack,
                            current_recv_window,
                        );

                        let is_data = packet.len() >= HEADER_SIZE && packet[2] & FLAG_DATA != 0;
                        let is_mtu_probe = if is_data
                            && guard.mtu_state == MtuState::Search
                            && guard.mtu_probe_wanted
                        {
                            guard.mtu_probeify_packet(&mut packet)
                        } else {
                            false
                        };

                        guard.register_sent(queued.seq, packet.clone(), is_mtu_probe);
                        guard.congestion.pacing.try_consume(
                            packet.len() as u32, std::time::Instant::now(),
                        );
                        batch.push((packet, queued.remote_addr));
                    }

                    let should_arm = was_outgoing_empty && !guard.outgoing.is_empty();
                    let rto = guard.rto as u64;
                    (batch, should_arm, rto)
                };

                let udp_clone = {
                    let guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.udp.clone()
                };
                if let Some(udp) = udp_clone {
                    for (pkt, addr) in &packets_to_send {
                        let _ = udp.send_to(pkt, *addr).await;
                    }
                }

                if should_arm_rto {
                    let now = TokioInstant::now();
                    next_rto_deadline = now + Duration::from_millis(new_rto_ms);
                    recovery_timer = RecoveryTimer::Tlp;
                    rto_sleep.as_mut().reset(
                        now + Duration::from_millis(1_000).min(Duration::from_millis(new_rto_ms)),
                    );
                } else if !packets_to_send.is_empty() {
                    let tlp_delay = {
                        let guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.congestion.ca_state == CaState::Open && guard.sacks == 0 {
                            let delay = if guard.srtt == 0 {
                                Duration::from_millis(1_000)
                            } else {
                                let extra = u64::from((guard.inflight() == 1) as u8) * 2;
                                Duration::from_millis(u64::from(guard.srtt) * 2 + extra)
                            };
                            Some(delay.min(
                                next_rto_deadline
                                    .saturating_duration_since(TokioInstant::now()),
                            ))
                        } else {
                            None
                        }
                    };
                    if let Some(delay) = tlp_delay {
                        recovery_timer = RecoveryTimer::Tlp;
                        rto_sleep.as_mut().reset(TokioInstant::now() + delay);
                    }
                }

                let (has_more, zero_window) = {
                    let guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                    (!guard.send_queue.is_empty(), guard.send_rwnd == 0)
                };
                if has_more && !zero_window {
                    pacing_sleep.as_mut().reset(TokioInstant::now() + Duration::from_millis(1));
                } else {
                    pacing_sleep.as_mut().reset(TokioInstant::now() + FAR_FUTURE);
                }
            }

            _ = &mut rto_sleep => {
                if recovery_timer == RecoveryTimer::RackReo {
                    let (retransmits, udp, addr, next_reo) = {
                        let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                        let (lost, next_reo) = guard.detect_losses();
                        if lost > 0 {
                            let inflight = guard.inflight();
                            guard.congestion.on_ack(&[], lost, inflight, Instant::now());
                        }
                        let packets = guard.fast_retransmit();
                        (packets, guard.udp.clone(), guard.remote_addr, next_reo)
                    };
                    if let (Some(udp), Some(addr)) = (udp, addr) {
                        for packet in retransmits {
                            let _ = udp.send_to(&packet, addr).await;
                        }
                    }
                    if let Some(delay) = next_reo {
                        recovery_timer = RecoveryTimer::RackReo;
                        rto_sleep.as_mut().reset(TokioInstant::now() + delay);
                    } else {
                        recovery_timer = RecoveryTimer::Rto;
                        rto_sleep.as_mut().reset(next_rto_deadline.max(TokioInstant::now()));
                    }
                    continue;
                }

                if recovery_timer == RecoveryTimer::Tlp {
                    let (probe, udp, addr, rto) = {
                        let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                        let probe = guard.tail_loss_probe();
                        (probe, guard.udp.clone(), guard.remote_addr, guard.rto)
                    };
                    if let (Some(packet), Some(udp), Some(addr)) = (probe, udp, addr) {
                        let _ = udp.send_to(&packet, addr).await;
                        next_rto_deadline = TokioInstant::now() + Duration::from_millis(u64::from(rto));
                    }
                    recovery_timer = RecoveryTimer::Rto;
                    rto_sleep.as_mut().reset(next_rto_deadline.max(TokioInstant::now()));
                    continue;
                }

                let (retransmits, udp, remote_addr, new_rto, should_close) = {
                    let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());

                    if guard.outgoing.is_empty() {
                        // False alarm — nothing to retransmit
                        rto_sleep.as_mut().reset(TokioInstant::now() + FAR_FUTURE);
                        continue;
                    }

                    registration.restore_on_stall(&mut guard, false);
                    guard.rto_timeouts += 1;

                    if guard.rto_timeouts >= MAX_RTO_TIMEOUTS {
                        // Exceeded max timeouts — fail the stream
                        (Vec::new(), None, None, 0u64, true)
                    } else {
                        guard.congestion.on_rto();
                        guard.tlp_in_flight = false;
                        guard.tlp_is_retrans = false;
                        if let Some(max_seq) = guard
                            .outgoing
                            .keys()
                            .copied()
                            .max_by_key(|&seq| seq.wrapping_sub(guard.remote_acked))
                        {
                            guard.congestion.high_seq = max_seq;
                        }
                        guard.rto = (guard.rto * 2).min(MAX_RTO_MS);
                        let retransmits = guard.packets_to_retransmit();
                        let rto = guard.rto as u64;
                        (retransmits, guard.udp.clone(), guard.remote_addr, rto, false)
                    }
                };

                if should_close {
                    // Fail all pending writes with timeout error
                    let pending: Vec<_> = {
                        let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                        std::mem::take(&mut guard.pending_writes)
                    };
                    for mut pw in pending {
                        if let Some(tx) = pw.tx.take() {
                            let _ = tx.send(Err(UdxError::Io(
                                std::io::Error::new(
                                    std::io::ErrorKind::TimedOut,
                                    "RTO timeout exceeded",
                                ),
                            )));
                        }
                    }
                    tracing::warn!("stream failed: exceeded max RTO timeouts");
                    break;
                }

                // Retransmit unACKed/unSACKed packets
                if let (Some(udp), Some(addr)) = (udp, remote_addr) {
                    tracing::debug!(
                        count = retransmits.len(),
                        rto_ms = new_rto,
                        "retransmitting packets"
                    );
                    for packet_bytes in retransmits {
                        let _ = udp.send_to(&packet_bytes, addr).await;
                    }
                }

                // Schedule next RTO check
                rto_sleep.as_mut().reset(
                    TokioInstant::now() + Duration::from_millis(new_rto),
                );
                recovery_timer = RecoveryTimer::Rto;
                next_rto_deadline = TokioInstant::now() + Duration::from_millis(new_rto);
            }

            // ── Zero-window heartbeat probe ─────────────────────────
            _ = zero_window_probe.tick() => {
                let (should_send, udp, addr, remote_id, seq, ack_val, recv_window) = {
                    let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.connected
                        && guard.send_rwnd == 0
                        && guard.outgoing.is_empty()
                        && !guard.send_queue.is_empty()
                        && guard.relay_target.is_none()
                    {
                        registration.restore_on_stall(&mut guard, true);
                        (
                            true,
                            guard.udp.clone(),
                            guard.remote_addr,
                            guard.remote_id,
                            guard.next_seq,
                            guard.next_remote_seq,
                            guard.advertised_recv_window(),
                        )
                    } else {
                        (false, None, None, 0, 0, 0, 0)
                    }
                };

                if should_send
                    && let (Some(udp), Some(addr)) = (udp, addr)
                {
                        let header = Header {
                            type_flags: FLAG_HEARTBEAT,
                            data_offset: 0,
                            remote_id,
                            recv_window,
                            seq,
                            ack: ack_val,
                        };
                        let packet = header.encode();
                        let _ = udp.send_to(&packet, addr).await;
                    }
            }
        }
    }

    // Every processor exit is terminal, including RTO exhaustion, a rejected
    // firewall hook, remote DESTROY, and local shutdown. Publish EOF and the
    // close notification from one common tail so no exit path can leave a
    // reader or connection manager waiting forever.
    let (read_tx, close_tx, close_watch_tx) = {
        let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.terminate();
        (
            guard.read_tx.clone(),
            guard.close_tx.take(),
            guard.close_watch_tx.clone(),
        )
    };
    let _ = read_tx.send(StreamEvent::End).await;
    if let Some(tx) = close_tx {
        let _ = tx.send(());
    }
    close_watch_tx.send_replace(true);
}

// ── Packet building ──────────────────────────────────────────────────────────

/// Build a wire-format DATA packet (header + payload).
#[cfg(test)]
pub(crate) fn build_data_packet(remote_id: u32, seq: u32, ack: u32, payload: &[u8]) -> Vec<u8> {
    build_data_packet_with_window(remote_id, seq, ack, DEFAULT_RWND, payload)
}

pub(crate) fn build_data_packet_with_window(
    remote_id: u32,
    seq: u32,
    ack: u32,
    recv_window: u32,
    payload: &[u8],
) -> Vec<u8> {
    let header = Header {
        type_flags: FLAG_DATA,
        data_offset: 0,
        remote_id,
        recv_window,
        seq,
        ack,
    };
    let mut packet = Vec::with_capacity(HEADER_SIZE + payload.len());
    packet.extend_from_slice(&header.encode());
    packet.extend_from_slice(payload);
    packet
}

pub(crate) fn build_message_packet(
    remote_id: u32,
    seq: u32,
    ack: u32,
    recv_window: u32,
    payload: &[u8],
) -> Vec<u8> {
    let header = Header {
        type_flags: FLAG_MESSAGE,
        data_offset: 0,
        remote_id,
        recv_window,
        seq,
        ack,
    };
    let mut packet = Vec::with_capacity(HEADER_SIZE + payload.len());
    packet.extend_from_slice(&header.encode());
    packet.extend_from_slice(payload);
    packet
}

// ── send_data_packets ────────────────────────────────────────────────────────

/// Build, register, and send DATA packets for a write.
///
/// Packets are stored in the outgoing buffer *before* being sent on the wire,
/// ensuring the retransmission engine can resend them if ACKs don't arrive.
pub(crate) async fn send_data_packets(
    inner: &Arc<Mutex<StreamInner>>,
    remote_addr: SocketAddr,
    remote_id: u32,
    first_seq: u32,
    current_ack: u32,
    recv_window: u32,
    data: &[u8],
) -> Result<()> {
    let max_payload = inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .max_payload();
    let chunks: Vec<&[u8]> = if data.is_empty() {
        vec![&[]]
    } else {
        data.chunks(max_payload).collect()
    };

    let mut packets: Vec<(u32, Vec<u8>)> = Vec::with_capacity(chunks.len());
    for (i, chunk) in chunks.iter().enumerate() {
        let seq = first_seq.wrapping_add(i as u32);
        packets.push((
            seq,
            build_data_packet_with_window(remote_id, seq, current_ack, recv_window, chunk),
        ));
    }

    {
        let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.outgoing.is_empty() && guard.send_queue.is_empty() {
            guard
                .congestion
                .on_transmit_start(std::time::Instant::now());
        }
        guard.queue_for_send(packets, remote_addr);
    }
    Ok(())
}

// ── send_ack ─────────────────────────────────────────────────────────────────

/// Send an ACK packet, optionally including SACK ranges.
///
/// When `sack_ranges` is non-empty, the packet includes FLAG_SACK followed by
/// the ranges. Current C libudx leaves `data_offset` at zero for these ACK-only
/// packets; the remaining datagram is therefore interpreted as SACK blocks.
async fn send_ack(
    udp: &Option<super::socket::SocketSender>,
    remote_addr: Option<SocketAddr>,
    remote_id: u32,
    seq: u32,
    ack: u32,
    recv_window: u32,
    sack_ranges: &[SackRange],
) {
    if let (Some(udp), Some(addr)) = (udp.as_ref(), remote_addr) {
        let packet = build_ack_packet(remote_id, seq, ack, recv_window, sack_ranges);
        let _ = udp.send_to(&packet, addr).await;
    }
}

fn build_ack_packet(
    remote_id: u32,
    seq: u32,
    ack: u32,
    recv_window: u32,
    sack_ranges: &[SackRange],
) -> Vec<u8> {
    let sack_byte_len = sack_ranges.len() * 8;
    let header = Header {
        type_flags: if sack_ranges.is_empty() { 0 } else { FLAG_SACK },
        data_offset: 0,
        remote_id,
        recv_window,
        seq,
        ack,
    };
    let mut packet = Vec::with_capacity(HEADER_SIZE + sack_byte_len);
    packet.extend_from_slice(&header.encode());
    if !sack_ranges.is_empty() {
        let mut sack_buf = vec![0u8; sack_byte_len];
        encode_sack(sack_ranges, &mut sack_buf);
        packet.extend_from_slice(&sack_buf);
    }
    packet
}

async fn send_heartbeat(
    udp: &Option<super::socket::SocketSender>,
    remote_addr: Option<SocketAddr>,
    remote_id: u32,
    seq: u32,
    ack: u32,
    recv_window: u32,
) {
    if let (Some(udp), Some(addr)) = (udp.as_ref(), remote_addr) {
        let header = Header {
            type_flags: FLAG_HEARTBEAT,
            data_offset: 0,
            remote_id,
            recv_window,
            seq,
            ack,
        };
        let _ = udp.send_to(&header.encode(), addr).await;
    }
}

#[cfg(test)]
mod registration_tests {
    use super::*;

    #[test]
    fn poisoned_demux_removal_keeps_cleanup_unconfirmed() {
        let (incoming_tx, _incoming_rx) = mpsc::channel(1);
        let registration = StreamRegistration::new(7, incoming_tx.clone());
        let streams = Arc::new(Mutex::new(std::collections::HashMap::from([(
            7,
            incoming_tx,
        )])));
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = streams.lock().expect("owned map starts healthy");
            panic!("owned demux poison fixture");
        }));
        assert!(poisoned.is_err());
        assert!(streams.is_poisoned());
        registration.unregister_owned(&streams);
        // Empty local route bookkeeping cannot erase an unobserved map removal.
        assert!(registration.current_socket().is_none());
        assert!(!registration.cleanup_confirmed());
        registration.unregister_all();
        assert!(!registration.cleanup_confirmed());
    }

    #[test]
    fn commit_missing_candidate_returns_not_found() {
        let (incoming_tx, _incoming_rx) = mpsc::channel(1);
        let registration = StreamRegistration::new(7, incoming_tx);

        let error = registration
            .commit_candidate(1, || Ok(()))
            .expect_err("missing route candidates must be reported");

        assert!(matches!(
            error,
            UdxError::Io(ref error) if error.kind() == std::io::ErrorKind::NotFound
        ));
    }
}

#[cfg(test)]
mod mtu_tests {
    use super::*;

    #[test]
    fn active_route_revision_never_reuses_a_previous_identity() {
        let mut inner = make_stream_inner();
        inner.advance_route_revision();
        let first = inner.route_revision;
        // Every installation, even of an equal endpoint, receives a new revision.
        inner.advance_route_revision();
        assert_ne!(inner.route_revision, first);
        inner.route_revision = Some(u64::MAX);
        inner.advance_route_revision();
        assert_eq!(inner.route_revision, None);
        inner.advance_route_revision();
        assert_eq!(inner.route_revision, None);
    }

    #[tokio::test]
    async fn route_snapshots_reject_replacement_stream_and_same_endpoint_aba() {
        fn fixture(
            sender: super::super::socket::SocketSender,
        ) -> (
            Arc<Mutex<StreamInner>>,
            super::super::async_stream::UdxStreamControl,
            oneshot::Receiver<()>,
        ) {
            let mut state = make_stream_inner();
            let (close_tx, close_rx) = oneshot::channel();
            state.close_tx = Some(close_tx);
            state.close_watch_tx = watch::channel(false).0;
            state.connected = true;
            state.udp = Some(sender);
            state.remote_addr = Some("127.0.0.1:4242".parse().unwrap());
            state.advance_route_revision();
            let inner = Arc::new(Mutex::new(state));
            let (incoming, _receiver) = mpsc::channel(1);
            let registration = Arc::new(StreamRegistration::new(7, incoming));
            let control = super::super::async_stream::UdxStreamControl::from_parts(
                Arc::clone(&inner),
                registration,
            );
            (inner, control, close_rx)
        }
        let runtime = crate::UdxRuntime::new().unwrap();
        let socket = runtime.create_socket().await.unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let exercise = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (inner, control, _closed) = fixture(socket.sender().unwrap());
            assert!(!control.is_closed());
            let sender = inner.lock().unwrap().udp.take();
            assert!(control.route_snapshot().is_none());
            inner.lock().unwrap().udp = sender;
            let first = control.route_snapshot().unwrap();
            assert!(first.same_route(&control.route_snapshot().unwrap()));
            let (_replacement_inner, replacement, _replacement_closed) =
                fixture(socket.sender().unwrap());
            assert!(!first.same_route(&replacement.route_snapshot().unwrap()));
            {
                let mut state = inner.lock().unwrap();
                state.remote_addr = Some("127.0.0.1:4243".parse().unwrap());
                state.advance_route_revision();
                state.remote_addr = Some(first.remote_addr());
                state.advance_route_revision();
            }
            let returned = control.route_snapshot().unwrap();
            assert_eq!(first.remote_addr(), returned.remote_addr());
            assert!(!first.same_route(&returned));
            inner.lock().unwrap().route_revision = None;
            assert!(control.route_snapshot().is_none());
            {
                let mut state = inner.lock().unwrap();
                state.route_revision = Some(3);
                state.connected = false;
            }
            assert!(control.route_snapshot().is_none());
            inner.lock().unwrap().connected = true;
            assert!(control.route_snapshot().is_some());
            inner.lock().unwrap().terminate_immediately();
            assert!(control.is_closed());
            // A stale connected bit cannot revive a closed stream's route evidence.
            inner.lock().unwrap().connected = true;
            assert!(control.route_snapshot().is_none());
        }));
        let cleanup = socket.close().await;
        if let Err(panic) = exercise {
            std::panic::resume_unwind(panic);
        }
        cleanup.unwrap();
    }

    fn make_stream_inner() -> StreamInner {
        let (read_tx, _read_rx) = mpsc::channel(MAX_APP_READ_EVENTS);
        let (message_tx, _message_rx) = mpsc::channel(MAX_MESSAGE_EVENTS);
        StreamInner {
            remote_id: 0,
            remote_addr: None,
            connected: false,
            next_seq: 0,
            pending_writes: Vec::new(),
            outgoing: BTreeMap::new(),
            next_remote_seq: 0,
            remote_acked: 0,
            recv_buf: BTreeMap::new(),
            recv_out_of_order_bytes: 0,
            recv_app_bytes: 0,
            window_update_pending: false,
            raw_bytes_written: 0,
            raw_bytes_read: 0,
            traffic: Arc::new(StreamTrafficCounters::default()),
            srtt: 0,
            rttvar: 0,
            rto: INITIAL_RTO_MS,
            rto_timeouts: 0,
            retransmit_count: 0,
            fast_recovery_count: 0,
            rtt_min: u32::MAX,
            rtt_min_samples: VecDeque::new(),
            rack_rtt: 0,
            rack_time_sent: None,
            rack_next_seq: 0,
            rack_fack: 0,
            reordering_seen: false,
            sacks: 0,
            tlp_permitted: false,
            tlp_in_flight: false,
            tlp_is_retrans: false,
            tlp_end_seq: 0,
            send_rwnd: DEFAULT_RWND,
            send_wl1: 0,
            send_wl2: 0,
            mtu_state: MtuState::Base,
            mtu: MTU_BASE,
            mtu_probe_size: MTU_BASE,
            mtu_probe_count: 0,
            mtu_probe_wanted: false,
            mtu_max: MTU_MAX,
            route_ipv6: false,
            udp: None,
            candidate_route: None,
            reserved_proof_messages: false,
            next_route_generation: 1,
            route_revision: Some(0),
            read_tx,
            message_tx,
            close_tx: None,
            close_watch_tx: watch::channel(true).0,
            notify_tx: None,
            congestion: crate::native::congestion::CongestionController::new(
                MAX_PAYLOAD as u32,
                INITIAL_RTO_MS,
            ),
            send_queue: VecDeque::new(),
            send_buffer_bytes: 0,
            write_waker: None,
            ack_notify: Arc::new(Notify::new()),
            write_capacity_changed: Arc::new(Notify::new()),
            relay_target: None,
            ended: false,
            firewall_hook: None,
            firewall_socket: None,
        }
    }

    #[tokio::test]
    async fn bounded_writers_preserve_capacity_and_wake_on_close() {
        use std::sync::atomic::AtomicUsize;
        use std::task::{Context, Wake, Waker};
        use tokio::io::AsyncWriteExt;

        #[derive(Default)]
        struct WakeCount(AtomicUsize);
        impl Wake for WakeCount {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let runtime = crate::UdxRuntime::new().unwrap();
        let socket_a = runtime.create_socket().await.unwrap();
        let socket_b = runtime.create_socket().await.unwrap();
        socket_a.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        socket_b.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let stream_a = runtime.create_stream(41).await.unwrap();
        let stream_b = runtime.create_stream(42).await.unwrap();
        stream_a
            .connect(&socket_a, 42, socket_b.local_addr().await.unwrap())
            .await
            .unwrap();
        stream_b
            .connect(&socket_b, 41, socket_a.local_addr().await.unwrap())
            .await
            .unwrap();
        let inner = Arc::clone(&stream_a.inner);
        let mut raw = stream_a.into_async_stream();
        let control = raw.control();
        let other_control = control.clone();
        let payload = vec![0x53; MAX_SEND_BUFFER_BYTES * 2];
        let counters: [Arc<WakeCount>; 3] = std::array::from_fn(|_| Arc::default());
        let wakers = counters
            .each_ref()
            .map(|counter| Waker::from(counter.clone()));
        let mut first = Box::pin(control.write_ordered(&payload));
        // No executor yield occurs before these distinct waiters register.
        assert!(
            std::future::Future::poll(first.as_mut(), &mut Context::from_waker(&wakers[0]))
                .is_pending()
        );
        {
            let state = inner.lock().unwrap();
            assert!(state.send_buffer_bytes <= MAX_SEND_BUFFER_BYTES);
            assert_eq!(state.write_capacity_payload(), 0);
        }
        let mut second = Box::pin(other_control.write_ordered(b"other writer"));
        assert!(
            std::future::Future::poll(second.as_mut(), &mut Context::from_waker(&wakers[1]))
                .is_pending()
        );
        let mut third = Box::pin(raw.write_all(b"raw writer"));
        assert!(
            std::future::Future::poll(third.as_mut(), &mut Context::from_waker(&wakers[2]))
                .is_pending()
        );
        control.destroy();
        tokio::time::timeout(Duration::from_secs(3), control.closed())
            .await
            .expect("stream did not close");
        // A shared single-slot waker would notify only the final raw writer.
        for counter in &counters {
            assert!(
                counter.0.load(Ordering::SeqCst) > 0,
                "capacity waiter was not notified"
            );
        }
        let (first, second, third) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(first, second, third)
        })
        .await
        .expect("capacity waiters outlived stream close");
        assert!(first.is_err());
        assert!(second.is_err());
        assert!(third.is_err());
    }

    fn aged_sent_packet(seq: u32, age: Duration) -> SentPacket {
        SentPacket {
            packet: build_data_packet(1, seq, 0, b"x"),
            time_sent: Instant::now() - age,
            retransmit_count: 0,
            sacked: false,
            is_mtu_probe: false,
            lost: false,
            rate_info: None,
        }
    }

    #[test]
    fn rack_marks_only_older_transmissions_lost() {
        let mut inner = make_stream_inner();
        inner.next_seq = 4;
        inner
            .outgoing
            .insert(1, aged_sent_packet(1, Duration::from_millis(20)));
        inner
            .outgoing
            .insert(2, aged_sent_packet(2, Duration::from_millis(20)));
        inner
            .outgoing
            .insert(3, aged_sent_packet(3, Duration::from_millis(5)));

        inner.on_sack(&[SackRange { start: 3, end: 4 }]);
        let (lost, timeout) = inner.detect_losses();

        assert_eq!(lost, 2);
        assert!(timeout.is_none());
        assert!(inner.outgoing.get(&1).is_some_and(|packet| packet.lost));
        assert!(inner.outgoing.get(&2).is_some_and(|packet| packet.lost));
        assert!(inner.outgoing.get(&3).is_some_and(|packet| packet.sacked));
    }

    #[test]
    fn tlp_retransmits_newest_outstanding_packet_once() {
        let mut inner = make_stream_inner();
        inner.next_seq = 3;
        inner.tlp_permitted = true;
        inner
            .outgoing
            .insert(1, aged_sent_packet(1, Duration::from_millis(5)));
        inner
            .outgoing
            .insert(2, aged_sent_packet(2, Duration::from_millis(5)));

        let probe = inner.tail_loss_probe().expect("tail-loss probe");
        let header = Header::decode(&probe).expect("valid UDX packet");
        assert_eq!(header.seq, 2);
        assert!(inner.tlp_in_flight);
        assert!(inner.tlp_is_retrans);
        assert_eq!(inner.tlp_end_seq, 2);
        assert!(inner.tail_loss_probe().is_none());
    }

    #[test]
    fn raw_read_bytes_count_only_first_delivery() {
        let mut inner = make_stream_inner();

        let first = inner.receive_data(0, vec![1, 2, 3], FLAG_DATA);
        assert_eq!(first.len(), 1);
        assert_eq!(inner.raw_bytes_read, 3);

        // Retransmitting an already delivered sequence must not double-count.
        assert!(inner.receive_data(0, vec![1, 2, 3], FLAG_DATA).is_empty());
        assert_eq!(inner.raw_bytes_read, 3);

        // Out-of-order bytes count when they are eventually delivered.
        assert!(inner.receive_data(2, vec![7, 8], FLAG_DATA).is_empty());
        assert_eq!(inner.raw_bytes_read, 3);
        let drained = inner.receive_data(1, vec![4, 5, 6], FLAG_DATA);
        assert_eq!(drained.len(), 2);
        assert_eq!(inner.raw_bytes_read, 8);
    }

    #[test]
    fn receive_window_tracks_all_unread_bytes() {
        let mut inner = make_stream_inner();

        let events = inner.receive_data(0, vec![1; 1024], FLAG_DATA);
        assert_eq!(events.len(), 1);
        assert_eq!(inner.advertised_recv_window(), DEFAULT_RWND - 1024);

        // A duplicate already below the cumulative receive sequence must not
        // charge the receive window twice.
        assert!(inner.receive_data(0, vec![2; 1024], FLAG_DATA).is_empty());
        assert_eq!(inner.advertised_recv_window(), DEFAULT_RWND - 1024);

        // Out-of-order bytes are resident inside the UDX reorder buffer and
        // consume transport receive-window capacity until the gap is filled.
        assert!(inner.receive_data(2, vec![3; 2048], FLAG_DATA).is_empty());
        assert_eq!(inner.advertised_recv_window(), DEFAULT_RWND - 3072);
        assert!(inner.receive_data(2, vec![4; 2048], FLAG_DATA).is_empty());
        assert_eq!(inner.advertised_recv_window(), DEFAULT_RWND - 3072);

        let drained = inner.receive_data(1, vec![5; 1024], FLAG_DATA);
        assert_eq!(drained.len(), 2);
        assert_eq!(inner.recv_out_of_order_bytes, 0);
        assert_eq!(inner.recv_app_bytes, 4096);
        assert_eq!(inner.advertised_recv_window(), DEFAULT_RWND - 4096);

        inner.app_consumed(4096);
        assert_eq!(inner.advertised_recv_window(), DEFAULT_RWND);
    }

    #[test]
    fn receive_window_rejects_out_of_order_payload_after_buffer_is_full() {
        let mut inner = make_stream_inner();
        inner.recv_out_of_order_bytes = DEFAULT_RWND as usize;

        let seq = inner.next_remote_seq.wrapping_add(1);
        let events = inner.receive_data(seq, vec![1], FLAG_DATA);
        assert!(events.is_empty());
        assert!(inner.recv_buf.is_empty());
        assert_eq!(inner.recv_out_of_order_bytes, DEFAULT_RWND as usize);
    }

    #[test]
    fn receive_window_rejects_far_future_empty_packets() {
        let mut inner = make_stream_inner();
        let far = inner.next_remote_seq.wrapping_add(MAX_RECV_WINDOW_PACKETS);

        assert!(inner.receive_data(far, Vec::new(), FLAG_DATA).is_empty());
        assert!(inner.recv_buf.is_empty());
    }

    #[test]
    fn data_packet_can_advertise_current_receive_window() {
        let packet = build_data_packet_with_window(7, 11, 13, 1234, b"data");
        let header = Header::decode(&packet).expect("valid generated header");
        assert_eq!(header.recv_window, 1234);
    }

    #[test]
    fn non_data_headers_advertise_current_send_sequence() {
        let message = build_message_packet(7, 42, 13, 1234, b"message");
        let message_header = Header::decode(&message).expect("message header");
        assert_eq!(message_header.seq, 42);

        let ack = build_ack_packet(7, 42, 13, 1234, &[]);
        let ack_header = Header::decode(&ack).expect("ACK header");
        assert_eq!(ack_header.seq, 42);
    }

    #[test]
    fn sack_ack_uses_zero_data_offset_like_libudx() {
        let packet = build_ack_packet(7, 42, 13, 1234, &[SackRange { start: 15, end: 17 }]);
        let header = Header::decode(&packet).expect("SACK header");

        assert!(header.has_flag(FLAG_SACK));
        assert_eq!(header.data_offset, 0);
        assert_eq!(header.seq, 42);
        assert_eq!(&packet[HEADER_SIZE..], &[15, 0, 0, 0, 17, 0, 0, 0]);
    }

    #[test]
    fn queued_packet_refreshes_piggyback_ack_and_receive_window() {
        let mut packet = build_data_packet_with_window(7, 11, 13, 1234, b"data");
        refresh_piggyback_header(&mut packet, 21, 987);

        let header = Header::decode(&packet).expect("valid refreshed header");
        assert_eq!(header.seq, 11);
        assert_eq!(header.ack, 21);
        assert_eq!(header.recv_window, 987);
        assert_eq!(&packet[HEADER_SIZE..], b"data");
    }

    fn sent_packet(seq: u32) -> SentPacket {
        SentPacket {
            packet: build_data_packet(0, seq, 0, &[]),
            time_sent: Instant::now(),
            retransmit_count: 1,
            sacked: false,
            is_mtu_probe: false,
            lost: false,
            rate_info: None,
        }
    }

    #[test]
    fn receive_data_wraps_sequence_numbers() {
        let mut inner = make_stream_inner();
        inner.next_remote_seq = u32::MAX;

        let before_wrap = inner.receive_data(u32::MAX, vec![1], FLAG_DATA);
        assert_eq!(before_wrap.len(), 1);
        assert_eq!(inner.next_remote_seq, 0);

        let after_wrap = inner.receive_data(0, vec![2], FLAG_DATA);
        assert_eq!(after_wrap.len(), 1);
        assert_eq!(inner.next_remote_seq, 1);

        assert!(inner.receive_data(u32::MAX, vec![3], FLAG_DATA).is_empty());
    }

    #[test]
    fn sack_ranges_can_span_sequence_wrap() {
        let mut inner = make_stream_inner();
        inner.next_remote_seq = u32::MAX - 1;
        inner.recv_buf.insert(
            u32::MAX,
            RecvdPacket {
                payload: Vec::new(),
                flags: FLAG_DATA,
            },
        );
        inner.recv_buf.insert(
            0,
            RecvdPacket {
                payload: Vec::new(),
                flags: FLAG_DATA,
            },
        );

        assert_eq!(
            inner.sack_ranges(),
            vec![SackRange {
                start: u32::MAX,
                end: 1,
            }]
        );
    }

    #[test]
    fn cumulative_ack_zero_advances_across_sequence_wrap() {
        let mut inner = make_stream_inner();
        inner.remote_acked = u32::MAX;
        inner.outgoing.insert(u32::MAX, sent_packet(u32::MAX));

        let (completed, _) = inner.on_cumulative_ack(0);

        assert!(completed.is_empty());
        assert_eq!(inner.remote_acked, 0);
        assert!(inner.outgoing.is_empty());
    }

    #[test]
    fn cumulative_ack_removes_wrapped_sequence_range() {
        let mut inner = make_stream_inner();
        inner.remote_acked = u32::MAX - 1;
        inner.outgoing.insert(u32::MAX, sent_packet(u32::MAX));
        inner.outgoing.insert(0, sent_packet(0));
        inner.outgoing.insert(1, sent_packet(1));

        let (tx, _rx) = oneshot::channel();
        inner.pending_writes.push(PendingWrite {
            ack_threshold: 1,
            tx: Some(tx),
        });

        let (completed, _) = inner.on_cumulative_ack(1);

        assert_eq!(completed.len(), 1);
        assert_eq!(inner.remote_acked, 1);
        assert_eq!(inner.outgoing.len(), 1);
        assert!(inner.outgoing.contains_key(&1));
    }

    #[test]
    fn reordered_packet_cannot_overwrite_newer_send_window() {
        let mut inner = make_stream_inner();
        inner.remote_acked = 4;

        inner.update_send_window(10, 4, 2048);
        assert_eq!(inner.send_rwnd, 2048);

        inner.update_send_window(9, 5, 1);
        assert_eq!(inner.send_rwnd, 2048, "older packet sequence is stale");

        inner.update_send_window(10, 3, 1);
        assert_eq!(inner.send_rwnd, 2048, "older ACK is stale");

        inner.update_send_window(10, 5, 4096);
        assert_eq!(inner.send_rwnd, 4096);
    }

    #[test]
    fn send_window_stale_guard_handles_sequence_wrap() {
        let mut inner = make_stream_inner();
        inner.remote_acked = u32::MAX;
        inner.send_wl1 = u32::MAX;
        inner.send_wl2 = u32::MAX;

        inner.update_send_window(0, 0, 1234);

        assert_eq!(inner.send_rwnd, 1234);
        assert_eq!(inner.send_wl1, 0);
        assert_eq!(inner.send_wl2, 0);
    }

    #[test]
    fn sack_range_marks_wrapped_members_only() {
        let mut inner = make_stream_inner();
        inner.remote_acked = u32::MAX;
        inner.next_seq = 2;
        inner.outgoing.insert(u32::MAX, sent_packet(u32::MAX));
        inner.outgoing.insert(0, sent_packet(0));
        inner.outgoing.insert(1, sent_packet(1));

        inner.on_sack(&[SackRange {
            start: u32::MAX,
            end: 1,
        }]);

        assert!(inner.outgoing[&u32::MAX].sacked);
        assert!(inner.outgoing[&0].sacked);
        assert!(!inner.outgoing[&1].sacked);
    }

    #[test]
    fn invalid_sack_ranges_are_ignored_like_libudx() {
        let mut inner = make_stream_inner();
        inner.remote_acked = 2;
        inner.next_seq = 6;
        for seq in 2..6 {
            inner.outgoing.insert(seq, sent_packet(seq));
        }

        inner.on_sack(&[
            // end is beyond the next sequence we could have sent
            SackRange { start: 5, end: 7 },
            // reversed and empty ranges
            SackRange { start: 5, end: 4 },
            SackRange { start: 4, end: 4 },
            // starts at next_seq
            SackRange { start: 6, end: 7 },
            // starts before the cumulative acknowledgement
            SackRange { start: 1, end: 3 },
        ]);

        assert!(inner.outgoing.values().all(|packet| !packet.sacked));
    }

    #[test]
    fn valid_sack_range_is_applied_while_invalid_neighbors_are_ignored() {
        let mut inner = make_stream_inner();
        inner.remote_acked = 2;
        inner.next_seq = 6;
        for seq in 2..6 {
            inner.outgoing.insert(seq, sent_packet(seq));
        }

        inner.on_sack(&[
            SackRange { start: 1, end: 3 },
            SackRange { start: 3, end: 5 },
            SackRange { start: 5, end: 7 },
        ]);

        assert!(!inner.outgoing[&2].sacked);
        assert!(inner.outgoing[&3].sacked);
        assert!(inner.outgoing[&4].sacked);
        assert!(!inner.outgoing[&5].sacked);
    }

    #[test]
    fn sack_ranges_match_libudx_block_limit() {
        let mut inner = make_stream_inner();

        // Create more disjoint ranges than the one-byte SACK extension length
        // can represent. Every even sequence is a separate one-packet range.
        for seq in (2..=128).step_by(2) {
            inner.recv_buf.insert(
                seq,
                RecvdPacket {
                    payload: Vec::new(),
                    flags: FLAG_DATA,
                },
            );
        }

        let ranges = inner.sack_ranges();
        assert_eq!(ranges.len(), MAX_SACK_RANGES);
        assert_eq!(ranges.len(), 50);
    }

    // T3: MTU state starts at BASE
    #[test]
    fn mtu_initial_state_is_base() {
        let inner = make_stream_inner();
        assert_eq!(inner.mtu_state, MtuState::Base);
        assert_eq!(inner.mtu, MTU_BASE);
        assert!(!inner.mtu_probe_wanted);
        assert_eq!(inner.mtu_probe_count, 0);
        assert_eq!(inner.mtu_probe_size, MTU_BASE);
        assert_eq!(inner.mtu_max, MTU_MAX);
    }

    #[test]
    fn mtu_os_route_cap_matches_libudx_connect_semantics() {
        let mut inner = make_stream_inner();
        inner.reset_mtu_for_route(false, Some(1300));
        assert_eq!(inner.mtu, MTU_BASE);
        assert_eq!(inner.mtu_max, 1300);
        assert_eq!(inner.mtu_probe_size, MTU_BASE);
        assert_eq!(inner.mtu_state, MtuState::Base);

        inner.reset_mtu_for_route(false, Some(MTU_BASE));
        assert_eq!(inner.mtu, MTU_BASE);
        assert_eq!(inner.mtu_max, MTU_BASE);
        assert_eq!(inner.mtu_state, MtuState::SearchComplete);

        inner.reset_mtu_for_route(false, Some(MTU_MAX + 500));
        assert_eq!(inner.mtu_max, MTU_MAX);
        assert_eq!(inner.mtu_state, MtuState::Base);
    }

    #[test]
    fn mtu_base_confirmation_can_be_zero_padding_probe() {
        let mut inner = make_stream_inner();
        inner.mtu_state = MtuState::Search;
        inner.mtu_probe_size = MTU_BASE;
        let payload = vec![0xA5; MAX_PAYLOAD];
        let mut packet = build_data_packet(0, 0, 0, &payload);
        assert_eq!(packet.len() + IPV4_HEADER_SIZE + UDP_HEADER_SIZE, MTU_BASE);
        assert!(inner.mtu_probeify_packet(&mut packet));
        assert_eq!(packet[3], 0);
        assert_eq!(packet.len() + IPV4_HEADER_SIZE + UDP_HEADER_SIZE, MTU_BASE);
    }

    #[test]
    fn mtu_payload_accounts_for_ip_udp_and_udx_headers() {
        let mut inner = make_stream_inner();
        inner.reset_mtu_for_route(false, None);
        assert_eq!(inner.max_payload(), 1152);
        assert_eq!(inner.congestion.mss(), 1152);

        inner.reset_mtu_for_route(true, None);
        assert_eq!(inner.max_payload(), 1132);
        assert_eq!(inner.congestion.mss(), 1132);
    }

    #[test]
    fn mtu_search_starts_only_after_first_real_ack() {
        let mut inner = make_stream_inner();
        let packet = build_data_packet(0, 0, 0, &[0x55; 16]);
        inner.register_sent(0, packet, false);

        assert_eq!(inner.mtu_state, MtuState::Base);
        assert!(!inner.mtu_probe_wanted);

        let _ = inner.on_cumulative_ack(1);
        assert_eq!(inner.mtu_state, MtuState::Search);
        assert!(inner.mtu_probe_wanted);
    }

    #[test]
    fn mtu_growth_keeps_cwnd_in_packets() {
        let mut inner = make_stream_inner();
        inner.mtu_state = MtuState::Search;
        inner.mtu_probe_size = MTU_BASE + MTU_STEP;
        let cwnd = inner.congestion.cwnd;
        inner.on_mtu_probe_acked();
        assert_eq!(inner.congestion.cwnd, cwnd);
        assert_eq!(inner.congestion.mss(), 1184); // 1232 - IPv4/UDP/UDX headers
    }

    // T5: MTU probe failure falls back gracefully — retransmit strips padding and increments failure count
    #[test]
    fn mtu_probe_failure_fallback() {
        let mut inner = make_stream_inner();
        inner.mtu_state = MtuState::Search;
        inner.mtu = MTU_BASE;

        let payload = vec![0xABu8; MAX_PAYLOAD];
        let packet = build_data_packet(0, 0, 0, &payload);
        inner.outgoing.insert(
            0,
            SentPacket {
                packet,
                time_sent: Instant::now(),
                retransmit_count: 0,
                sacked: false,
                is_mtu_probe: true,
                lost: false,
                rate_info: None,
            },
        );

        let retransmits = inner.packets_to_retransmit();
        assert_eq!(retransmits.len(), 1);
        assert_eq!(inner.mtu_probe_count, 1);
        assert!(
            !inner.outgoing[&0].is_mtu_probe,
            "probe flag should be cleared after retransmit"
        );
        assert_eq!(
            inner.outgoing[&0].packet[3], 0,
            "data_offset should be reset"
        );
        assert_eq!(
            inner.mtu_state,
            MtuState::Search,
            "still searching after 1 failure"
        );
        assert!(
            inner.mtu_probe_wanted,
            "should want another probe after non-terminal failure"
        );
    }

    // T6: Probe uses data_offset padding — probeify inflates packet to probe size
    #[test]
    fn mtu_probe_uses_data_offset_padding() {
        let mut inner = make_stream_inner();
        inner.mtu_state = MtuState::Search;
        inner.mtu_probe_size = MTU_BASE + MTU_STEP;

        let payload = vec![0xCDu8; MAX_PAYLOAD];
        let mut packet = build_data_packet(0, 0, 0, &payload);
        let original_len = packet.len();
        assert_eq!(original_len + IPV4_HEADER_SIZE + UDP_HEADER_SIZE, MTU_BASE);

        let ok = inner.mtu_probeify_packet(&mut packet);
        assert!(ok, "probeify should succeed for nearly-full packet");
        assert_eq!(
            packet.len() + IPV4_HEADER_SIZE + UDP_HEADER_SIZE,
            MTU_BASE + MTU_STEP,
            "full path packet should be inflated to probe size"
        );
        assert_eq!(
            packet[3] as usize, MTU_STEP,
            "data_offset should equal padding size"
        );

        let payload_start = HEADER_SIZE + MTU_STEP;
        assert_eq!(
            &packet[payload_start..],
            &payload[..],
            "original payload should be intact after padding"
        );
    }

    // T7: Probe ACK advances MTU without rescaling packet-count CWND
    #[test]
    fn mtu_probe_ack_advances_mtu() {
        let mut inner = make_stream_inner();
        inner.mtu_state = MtuState::Search;
        inner.mtu = MTU_BASE;
        inner.mtu_probe_size = MTU_BASE + MTU_STEP;

        inner.on_mtu_probe_acked();

        assert_eq!(inner.mtu, MTU_BASE + MTU_STEP);
        assert_eq!(inner.mtu_probe_count, 0);
        assert_eq!(inner.mtu_probe_size, MTU_BASE + 2 * MTU_STEP);
        assert!(inner.mtu_probe_wanted, "should want next probe");
        assert_eq!(
            inner.mtu_state,
            MtuState::Search,
            "still searching — haven't reached max"
        );
    }

    // T8: MTU_MAX_PROBES consecutive failures → SearchComplete
    #[test]
    fn mtu_max_probe_failures_completes_search() {
        let mut inner = make_stream_inner();
        inner.mtu_state = MtuState::Search;
        inner.mtu = MTU_BASE + MTU_STEP;

        for i in 0..MTU_MAX_PROBES {
            let payload = vec![0xEFu8; MAX_PAYLOAD];
            let packet = build_data_packet(0, i, 0, &payload);
            inner.outgoing.insert(
                i,
                SentPacket {
                    packet,
                    time_sent: Instant::now(),
                    retransmit_count: 0,
                    sacked: false,
                    is_mtu_probe: true,
                    lost: false,
                    rate_info: None,
                },
            );

            let _ = inner.packets_to_retransmit();
        }

        assert_eq!(inner.mtu_state, MtuState::SearchComplete);
        assert!(!inner.mtu_probe_wanted);
        assert_eq!(
            inner.mtu,
            MTU_BASE + MTU_STEP,
            "MTU frozen at last successful value"
        );
    }
}

#[cfg(test)]
mod packet_layout_tests {
    use super::*;

    fn header_with_flags(type_flags: u8) -> Header {
        Header {
            type_flags,
            data_offset: 0,
            remote_id: 42,
            recv_window: DEFAULT_RWND,
            seq: 1,
            ack: 0,
        }
    }

    #[test]
    fn packet_layout_rejects_offset_past_datagram() {
        let mut hdr = header_with_flags(FLAG_DATA);
        hdr.data_offset = 8;
        assert!(!has_valid_packet_layout(&hdr, HEADER_SIZE + 7));
        assert!(has_valid_packet_layout(&hdr, HEADER_SIZE + 8));
    }

    #[test]
    fn packet_layout_accepts_misaligned_sack_extension_like_libudx() {
        let mut hdr = header_with_flags(FLAG_SACK | FLAG_DATA);
        hdr.data_offset = 7;
        assert!(has_valid_packet_layout(&hdr, HEADER_SIZE + 7));

        hdr.data_offset = 8;
        assert!(has_valid_packet_layout(&hdr, HEADER_SIZE + 8));
    }
}
