#![forbid(unsafe_code)]

//! Owned, one-way H.264 WebRTC transport. Signaling belongs to Centeral's
//! authenticated session; this module never discovers or authorizes accounts.

use std::collections::VecDeque;
use std::net::SocketAddr;
#[cfg(feature = "provider-route")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use crate::types::{EncodedFrame, ReceivedFrame, StreamBinding as BoundSession};
use str0m::bwe::{Bitrate, BweKind};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::channel::{ChannelId, Reliability};
use str0m::format::Codec;
use str0m::media::{Direction, Frequency, KeyframeRequestKind, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

const MAX_ACCESS_UNIT: usize = 2 * 1024 * 1024;
const MAX_QUEUED_BYTES: usize = 4 * 1024 * 1024;
const MAX_QUEUED_FRAMES: usize = 2;
const MAX_SDP_BYTES: usize = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_SEND_WAIT: Duration = Duration::from_millis(50);
const CONTROL_LABEL: &str = "centeral.desktop.control";
const MAX_CONTROL_BYTES: usize = 1024;
const MAX_CONTROL_BUFFER: usize = 32 * MAX_CONTROL_BYTES;
#[cfg(feature = "provider-route")]
const MAX_CONTROL_FLUSH_BUDGET: Duration = Duration::from_secs(2);

#[cfg(feature = "provider-route")]
pub const MAX_PROVIDER_DATAGRAM_BYTES: usize = 65_507;

#[cfg(feature = "provider-route")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TransportRouteMode {
    #[default]
    DirectUdp,
    /// Provider delivery can introduce ordered head-of-line delay.
    ProviderOrderedDatagram,
}

/// One accepted Provider route's validated peer terminal intent. This is not
/// proof of terminal confirmation, input release, or any worker join.
#[cfg(feature = "provider-route")]
#[derive(Clone, Default)]
pub struct PeerStopIntent(Arc<AtomicBool>);

#[cfg(feature = "provider-route")]
impl PeerStopIntent {
    #[cfg(any(feature = "controller", test))]
    pub(crate) fn mark(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub(crate) fn is_marked(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// The caller owns and joins the authenticated provider session workers. These
/// bounded channels carry complete datagrams for this one accepted stream only.
#[cfg(feature = "provider-route")]
pub struct ProviderDatagramIo {
    pub outbound: mpsc::Sender<Vec<u8>>,
    pub inbound: mpsc::Receiver<Vec<u8>>,
    pub failure: watch::Receiver<Option<String>>,
    pub peer_stop_intent: PeerStopIntent,
}

#[cfg(feature = "provider-route")]
impl ProviderDatagramIo {
    fn ensure_active(&self) -> Result<(), String> {
        if let Some(error) = self.failure.borrow().as_ref() {
            return Err(format!("provider datagram route failed: {error}"));
        }
        if self.failure.has_changed().is_err()
            || self.outbound.is_closed()
            || self.inbound.is_closed()
        {
            return Err("provider datagram route closed".into());
        }
        Ok(())
    }

    /// A full packet queue is network loss, not compressed-frame replacement.
    fn try_send(&self, bytes: &[u8]) -> Result<bool, String> {
        self.ensure_active()?;
        validate_provider_packet(bytes)?;
        match self.outbound.try_send(bytes.to_vec()) {
            Ok(()) => Ok(true),
            Err(mpsc::error::TrySendError::Full(_)) => Ok(false),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err("provider datagram sender closed".into())
            }
        }
    }
}

#[cfg(feature = "provider-route")]
fn validate_provider_packet(packet: &[u8]) -> Result<(), String> {
    if packet.is_empty() || packet.len() > MAX_PROVIDER_DATAGRAM_BYTES {
        return Err("provider datagram exceeds the media packet limit".into());
    }
    Ok(())
}

#[cfg(feature = "provider-route")]
async fn receive_provider_packet(
    receiver: Option<&mut mpsc::Receiver<Vec<u8>>>,
) -> Option<Vec<u8>> {
    match receiver {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(feature = "provider-route")]
async fn provider_route_failed(receiver: Option<&mut watch::Receiver<Option<String>>>) -> String {
    let Some(receiver) = receiver else {
        return std::future::pending().await;
    };
    loop {
        if let Some(error) = receiver.borrow_and_update().clone() {
            return format!("provider datagram route failed: {error}");
        }
        if receiver.changed().await.is_err() {
            return "provider datagram route owner ended".into();
        }
    }
}

impl BoundSession {
    fn validate(&self) -> Result<(), String> {
        if self.generation == 0
            || self.local_account.is_empty()
            || self.remote_account.is_empty()
            || self.session_id.is_empty()
            || self.local_account.len() > 256
            || self.remote_account.len() > 256
            || self.session_id.len() > 256
        {
            return Err("invalid desktop session binding".into());
        }
        Ok(())
    }
}

pub struct TransportConfig {
    /// A concrete local interface, with port zero permitted for allocation.
    pub bind_addr: SocketAddr,
    /// Candidate addresses received over the authenticated Centeral session.
    /// This first implementation does not add public STUN or TURN services.
    pub peer_routes: Vec<SocketAddr>,
    /// The actual encoder/decoder profile, e.g. constrained baseline level 3.1.
    pub h264_profile_level_id: u32,
    pub initial_bitrate_bps: u64,
}

impl TransportConfig {
    fn validate(&self) -> Result<(), String> {
        if self.bind_addr.ip().is_unspecified()
            || self.bind_addr.ip().is_multicast()
            || self.peer_routes.len() > 16
            || self.peer_routes.iter().any(|address| {
                address.port() == 0
                    || address.ip().is_unspecified()
                    || address.ip().is_multicast()
                    || address.is_ipv4() != self.bind_addr.is_ipv4()
            })
            || self.h264_profile_level_id == 0
            || self.h264_profile_level_id > 0x00ff_ffff
            || !(100_000..=100_000_000).contains(&self.initial_bitrate_bps)
        {
            return Err("invalid desktop media configuration".into());
        }
        Ok(())
    }
}

/// Intentionally lacks Debug: SDP contains ephemeral ICE credentials.
pub struct LocalSignal {
    pub binding: BoundSession,
    pub local_candidate: SocketAddr,
    pub sdp: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportState {
    Negotiating,
    Connected,
    Closed,
    Failed(String),
}

#[derive(Clone, Debug, Default)]
pub struct EncoderFeedback {
    pub keyframe_requests: u64,
    pub bitrate_bps: Option<u64>,
    pub sent_frames: u64,
    pub received_frames: u64,
    pub dropped_frames: u64,
    pub control_ready: bool,
    /// Residence in the local outgoing encoded-frame queue, sampled at dequeue.
    /// Excludes capture/encoding age and is not remote display latency.
    pub last_send_queue_age: Option<Duration>,
    /// Diagnostic-only snapshots; refreshed without notifying feedback observers.
    pub diagnostics: TransportDiagnostics,
    #[cfg(feature = "provider-route")]
    pub route_mode: TransportRouteMode,
    #[cfg(feature = "provider-route")]
    pub dropped_provider_packets: u64,
}

/// Bounded, local observations after writer admission. These are not frame delivery times.
#[derive(Clone, Debug, Default)]
pub struct TransportDiagnostics {
    queue: Option<QueueObservation>,
    egress: Option<EgressObservation>,
}

#[derive(Clone, Debug)]
struct QueueObservation {
    created_at: Instant,
    bytes: usize,
    packets: usize,
    age: Option<Duration>,
    invalid_age: bool,
    samples: u64,
    max_bytes: usize,
    max_packets: usize,
    max_age: Option<Duration>,
}

#[derive(Clone, Debug)]
struct EgressObservation {
    created_at: Instant,
    events: u64,
    bytes: u64,
    packets: u64,
    plis: u64,
    nacks: u64,
    rtt: Option<Duration>,
    loss: Option<f32>,
}

/// Only scalars are serialized; no peer addresses, SDP, RTP or absolute clock values.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct TransportDiagnosticsMetrics {
    pub stream_send_queue: Option<StreamSendQueueMetrics>,
    pub media_egress: Option<MediaEgressMetrics>,
}

/// Cached stream queue, including retransmissions/padding. Not the global pacer queue.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct StreamSendQueueMetrics {
    pub distinct_samples: u64,
    pub bytes: u64,
    pub packets: u64,
    /// Queue residence at the library's sample time, not at this observation.
    pub age_at_sample_us: Option<u64>,
    /// Age of the cached sample at host metrics publication.
    pub sample_staleness_us: Option<u64>,
    pub invalid_timestamps: bool,
    pub max_bytes: u64,
    pub max_packets: u64,
    pub max_age_at_sample_us: Option<u64>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MediaEgressMetrics {
    pub events: u64,
    /// Cumulative RTP bytes/packets, including retransmissions, as reported by str0m.
    pub bytes: u64,
    pub packets: u64,
    pub plis: u64,
    pub nacks: u64,
    /// Last RTCP receiver-report estimate, not one-way or display latency.
    pub rtcp_rtt_us: Option<u64>,
    pub rtcp_loss_fraction: Option<f32>,
    pub event_staleness_us: Option<u64>,
    pub invalid_timestamp: bool,
}

fn diagnostic_micros(value: Duration) -> u64 {
    value.as_micros().min(u64::MAX as u128) as u64
}

impl TransportDiagnostics {
    fn observe_queue(
        &mut self,
        created_at: Instant,
        bytes: usize,
        packets: usize,
        first_unsent: Option<Instant>,
    ) {
        if self
            .queue
            .as_ref()
            .is_some_and(|old| old.created_at == created_at)
        {
            return;
        }
        let age = first_unsent.and_then(|first| created_at.checked_duration_since(first));
        let old = self.queue.as_ref();
        self.queue = Some(QueueObservation {
            created_at,
            bytes,
            packets,
            age,
            invalid_age: first_unsent.is_some() && age.is_none(),
            samples: old.map_or(1, |old| old.samples.saturating_add(1)),
            max_bytes: old.map_or(bytes, |old| old.max_bytes.max(bytes)),
            max_packets: old.map_or(packets, |old| old.max_packets.max(packets)),
            max_age: old.and_then(|old| old.max_age).max(age),
        });
    }

    fn observe_egress(&mut self, stats: &str0m::stats::MediaEgressStats) {
        let events = self
            .egress
            .as_ref()
            .map_or(1, |old| old.events.saturating_add(1));
        self.egress = Some(EgressObservation {
            created_at: stats.timestamp,
            events,
            bytes: stats.bytes,
            packets: stats.packets,
            plis: stats.plis,
            nacks: stats.nacks,
            rtt: stats.rtt,
            loss: stats
                .loss
                .filter(|value| value.is_finite() && (0.0..=1.0).contains(value)),
        });
    }

    pub fn metrics(&self, now: Instant) -> Option<TransportDiagnosticsMetrics> {
        if self.queue.is_none() && self.egress.is_none() {
            return None;
        }
        Some(TransportDiagnosticsMetrics {
            stream_send_queue: self.queue.as_ref().map(|queue| {
                let staleness = now.checked_duration_since(queue.created_at);
                StreamSendQueueMetrics {
                    distinct_samples: queue.samples,
                    bytes: queue.bytes as u64,
                    packets: queue.packets as u64,
                    age_at_sample_us: queue.age.map(diagnostic_micros),
                    sample_staleness_us: staleness.map(diagnostic_micros),
                    invalid_timestamps: queue.invalid_age || staleness.is_none(),
                    max_bytes: queue.max_bytes as u64,
                    max_packets: queue.max_packets as u64,
                    max_age_at_sample_us: queue.max_age.map(diagnostic_micros),
                }
            }),
            media_egress: self.egress.as_ref().map(|egress| {
                let staleness = now.checked_duration_since(egress.created_at);
                MediaEgressMetrics {
                    events: egress.events,
                    bytes: egress.bytes,
                    packets: egress.packets,
                    plis: egress.plis,
                    nacks: egress.nacks,
                    rtcp_rtt_us: egress.rtt.map(diagnostic_micros),
                    rtcp_loss_fraction: egress.loss,
                    event_staleness_us: staleness.map(diagnostic_micros),
                    invalid_timestamp: staleness.is_none(),
                }
            }),
        })
    }
}

struct QueuedFrame {
    data: Arc<[u8]>,
    timestamp_90khz: u64,
    keyframe: bool,
    reset_decoder: bool,
    /// Original local capture time on send, or local media receipt time on receive.
    observed_at: Instant,
    /// Populated only after successful admission; never a capture/encode timestamp.
    queued_at: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitResult {
    Queued,
    NeedKeyframe,
    Closed,
}

struct QueueState {
    frames: VecDeque<QueuedFrame>,
    bytes: usize,
    waiting_for_keyframe: bool,
    keyframe_requested: bool,
    closed: bool,
    dropped: u64,
}

struct FrameQueue {
    state: Mutex<QueueState>,
    changed: Notify,
}

impl FrameQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(QueueState {
                frames: VecDeque::new(),
                bytes: 0,
                waiting_for_keyframe: true,
                keyframe_requested: true,
                closed: false,
                dropped: 0,
            }),
            changed: Notify::new(),
        }
    }

    fn push(&self, mut frame: QueuedFrame, discontinuity: bool) -> Result<SubmitResult, String> {
        if frame.data.is_empty() || frame.data.len() > MAX_ACCESS_UNIT {
            self.break_chain()?;
            return Err("H.264 access unit exceeds the media buffer limit".into());
        }
        let mut state = self.state.lock().map_err(|_| "media queue unavailable")?;
        if state.closed {
            return Ok(SubmitResult::Closed);
        }
        if discontinuity
            || state.frames.len() >= MAX_QUEUED_FRAMES
            || state.bytes.saturating_add(frame.data.len()) > MAX_QUEUED_BYTES
        {
            state.dropped = state.dropped.saturating_add(state.frames.len() as u64);
            state.frames.clear();
            state.bytes = 0;
            state.waiting_for_keyframe = true;
            state.keyframe_requested = true;
        }
        if state.waiting_for_keyframe && !frame.keyframe {
            state.dropped = state.dropped.saturating_add(1);
            drop(state);
            self.changed.notify_one();
            return Ok(SubmitResult::NeedKeyframe);
        }
        frame.reset_decoder |= state.waiting_for_keyframe;
        state.waiting_for_keyframe = false;
        if frame.keyframe {
            state.keyframe_requested = false;
        }
        state.bytes += frame.data.len();
        frame.queued_at = Some(Instant::now());
        state.frames.push_back(frame);
        drop(state);
        self.changed.notify_one();
        Ok(SubmitResult::Queued)
    }

    fn pop(&self) -> Result<Option<QueuedFrame>, String> {
        let mut state = self.state.lock().map_err(|_| "media queue unavailable")?;
        let frame = state.frames.pop_front();
        if let Some(frame) = &frame {
            state.bytes -= frame.data.len();
        }
        Ok(frame)
    }

    fn break_chain(&self) -> Result<(), String> {
        let mut state = self.state.lock().map_err(|_| "media queue unavailable")?;
        state.dropped = state.dropped.saturating_add(state.frames.len() as u64);
        state.frames.clear();
        state.bytes = 0;
        state.waiting_for_keyframe = true;
        state.keyframe_requested = true;
        drop(state);
        self.changed.notify_one();
        Ok(())
    }

    fn take_keyframe_request(&self) -> Result<bool, String> {
        let mut state = self.state.lock().map_err(|_| "media queue unavailable")?;
        Ok(std::mem::take(&mut state.keyframe_requested))
    }

    fn is_closed(&self) -> bool {
        self.state.lock().map(|state| state.closed).unwrap_or(true)
    }

    fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.closed = true;
            state.frames.clear();
            state.bytes = 0;
        }
        self.changed.notify_waiters();
    }

    async fn receive(&self) -> Result<Option<QueuedFrame>, String> {
        loop {
            let changed = self.changed.notified();
            if let Some(frame) = self.pop()? {
                return Ok(Some(frame));
            }
            if self
                .state
                .lock()
                .map_err(|_| "media queue unavailable")?
                .closed
            {
                return Ok(None);
            }
            changed.await;
        }
    }

    async fn ready(&self) -> Result<(), String> {
        loop {
            let changed = self.changed.notified();
            {
                let state = self.state.lock().map_err(|_| "media queue unavailable")?;
                if state.closed || state.keyframe_requested || !state.frames.is_empty() {
                    return Ok(());
                }
            }
            changed.await;
        }
    }

    fn dropped(&self) -> u64 {
        self.state.lock().map(|state| state.dropped).unwrap_or(0)
    }

    fn waiting_for_keyframe(&self) -> bool {
        self.state
            .lock()
            .map(|state| state.waiting_for_keyframe && !state.closed)
            .unwrap_or(false)
    }
}

enum Command {
    #[cfg(feature = "provider-route")]
    Close {
        binding: BoundSession,
        deadline: Instant,
    },
    #[cfg(feature = "provider-route")]
    FlushControl {
        binding: BoundSession,
        deadline: Instant,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Answer {
        binding: BoundSession,
        answer: SdpAnswer,
        peer_routes: Vec<SocketAddr>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    RequestKeyframe {
        binding: BoundSession,
    },
    Control {
        binding: BoundSession,
        payload: Vec<u8>,
    },
}

pub struct TransportSession {
    binding: BoundSession,
    host: bool,
    outgoing: Arc<FrameQueue>,
    incoming: Arc<FrameQueue>,
    commands: mpsc::Sender<Command>,
    stop: watch::Sender<bool>,
    state: watch::Receiver<TransportState>,
    feedback: watch::Receiver<EncoderFeedback>,
    control: tokio::sync::Mutex<mpsc::Receiver<Vec<u8>>>,
    task: Option<JoinHandle<Result<(), String>>>,
    #[cfg(feature = "provider-route")]
    graceful_close_requested: bool,
    #[cfg(feature = "provider-route")]
    graceful_close_error: Option<String>,
    #[cfg(feature = "controller")]
    peer_stop_intent: Option<PeerStopIntent>,
}

impl TransportSession {
    pub fn binding(&self) -> &BoundSession {
        &self.binding
    }

    pub fn state(&self) -> watch::Receiver<TransportState> {
        self.state.clone()
    }

    /// Called only after validating the bound host's immutable terminal receipt,
    /// before its ACK can permit the host to close the Provider session.
    #[cfg(feature = "controller")]
    pub(crate) fn expect_peer_stop(&self, binding: &BoundSession) -> Result<(), String> {
        self.require_binding(binding)?;
        if self.host {
            return Err("host cannot accept a host terminal receipt".into());
        }
        if let Some(intent) = &self.peer_stop_intent {
            intent.mark();
        }
        Ok(())
    }

    pub fn encoder_feedback(&self) -> watch::Receiver<EncoderFeedback> {
        self.feedback.clone()
    }

    /// Close host frame admission immediately while leaving control transport
    /// alive for its terminal handshake. Safe to repeat after closure/failure.
    #[cfg(feature = "provider-route")]
    pub fn stop_sending_media(&self, binding: &BoundSession) -> Result<(), String> {
        self.require_binding(binding)?;
        if !self.host {
            return Err("viewer cannot stop host media admission".into());
        }
        self.outgoing.close();
        Ok(())
    }

    /// Bound the FIFO control barrier, including command admission, to at most
    /// two seconds. The live reliable SCTP channel must drain its acknowledged
    /// buffer after earlier accepted writes. This is NOT proof that the peer
    /// application consumed a terminal message; that requires its matching ACK.
    #[cfg(feature = "provider-route")]
    pub async fn flush_control(
        &self,
        binding: &BoundSession,
        budget: Duration,
    ) -> Result<(), String> {
        self.require_binding(binding)?;
        if budget.is_zero() || budget > MAX_CONTROL_FLUSH_BUDGET {
            return Err(
                "desktop control flush budget must be greater than zero and at most two seconds"
                    .into(),
            );
        }
        if *self.stop.borrow()
            || !matches!(*self.state.borrow(), TransportState::Connected)
            || !self.feedback.borrow().control_ready
        {
            return Err("desktop control channel is not ready for flush".into());
        }
        let deadline = Instant::now()
            .checked_add(budget)
            .ok_or("desktop control flush deadline is invalid")?;
        let (reply, result) = oneshot::channel();
        tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), async {
            self.commands
                .send(Command::FlushControl {
                    binding: binding.clone(),
                    deadline,
                    reply,
                })
                .await
                .map_err(|_| "desktop media session closed before control flush".to_owned())?;
            result
                .await
                .map_err(|_| "desktop media session closed during control flush".to_owned())?
        })
        .await
        .map_err(|_| "desktop control flush timed out".to_owned())?
    }

    /// Input is permitted only by the separately consented controller. This
    /// transport preserves its ordered messages or closes on backpressure.
    pub fn send_control(&self, binding: &BoundSession, payload: Vec<u8>) -> Result<(), String> {
        self.require_binding(binding)?;
        if payload.is_empty() || payload.len() > MAX_CONTROL_BYTES {
            return Err("desktop control message exceeds its limit".into());
        }
        if !self.feedback.borrow().control_ready {
            return Err("desktop control channel is not ready".into());
        }
        if self
            .commands
            .try_send(Command::Control {
                binding: binding.clone(),
                payload,
            })
            .is_err()
        {
            self.stop.send_replace(true);
            return Err("desktop control queue is full or closed".into());
        }
        Ok(())
    }

    /// Retain already received terminal-protocol proof across transport closure.
    /// Callers must validate the terminal message and immutable session binding;
    /// this API must never admit buffered input after the live session closes.
    /// The controller must own one receive loop: do not race this against
    /// next_control, which intentionally rejects ordinary input after closure.
    #[cfg(feature = "provider-route")]
    pub async fn next_retained_control(&self) -> Option<Vec<u8>> {
        self.control.lock().await.recv().await
    }

    pub async fn next_control(&self) -> Option<Vec<u8>> {
        let payload = self.control.lock().await.recv().await?;
        if !matches!(*self.state.borrow(), TransportState::Connected) {
            return None;
        }
        Some(payload)
    }

    fn require_binding(&self, binding: &BoundSession) -> Result<(), String> {
        if self.binding != *binding {
            return Err("desktop session was replaced".into());
        }
        Ok(())
    }

    pub async fn apply_answer(
        &self,
        binding: &BoundSession,
        sdp: &str,
        peer_routes: Vec<SocketAddr>,
    ) -> Result<(), String> {
        self.require_binding(binding)?;
        if !self.host
            || sdp.len() > MAX_SDP_BYTES
            || peer_routes.is_empty()
            || peer_routes.len() > 16
        {
            return Err("unexpected desktop answer".into());
        }
        let answer = SdpAnswer::from_sdp_string(sdp).map_err(|_| "invalid desktop answer")?;
        let (reply, result) = oneshot::channel();
        self.commands
            .send(Command::Answer {
                binding: binding.clone(),
                answer,
                peer_routes,
                reply,
            })
            .await
            .map_err(|_| "desktop media session is closed")?;
        result
            .await
            .map_err(|_| "desktop media session closed before answer completed")?
    }

    pub fn submit_h264(
        &self,
        binding: &BoundSession,
        frame: EncodedFrame,
    ) -> Result<SubmitResult, String> {
        self.require_binding(binding)?;
        self.require_binding(&frame.binding)?;
        if !self.host {
            return Err("viewer cannot send captured media".into());
        }
        self.outgoing.push(
            QueuedFrame {
                data: frame.bytes,
                timestamp_90khz: frame.pts90k,
                keyframe: frame.keyframe,
                reset_decoder: false,
                observed_at: frame.captured_at,
                queued_at: None,
            },
            false,
        )
    }

    pub async fn next_frame(&self) -> Result<Option<ReceivedFrame>, String> {
        if self.host {
            return Err("host does not receive desktop video".into());
        }
        Ok(self.incoming.receive().await?.map(|frame| ReceivedFrame {
            binding: self.binding.clone(),
            bytes: frame.data,
            pts90k: frame.timestamp_90khz,
            keyframe: frame.keyframe,
            reset_decoder: frame.reset_decoder,
            received_at: frame.observed_at,
        }))
    }

    pub async fn request_keyframe(&self, binding: &BoundSession) -> Result<(), String> {
        self.require_binding(binding)?;
        if self.host {
            return Err("host cannot request incoming video".into());
        }
        self.commands
            .send(Command::RequestKeyframe {
                binding: binding.clone(),
            })
            .await
            .map_err(|_| "desktop media session is closed".into())
    }

    /// Force cancellation of only this owned RTC worker after cooperative stop
    /// fails. This never reports a clean stop. The handle remains owned across
    /// await so cancellation of the caller cannot detach the worker.
    #[cfg(feature = "provider-route")]
    pub async fn abort_and_join(&mut self) -> Result<(), String> {
        self.stop.send_replace(true);
        self.outgoing.close();
        self.incoming.close();
        let outcome = if let Some(task) = self.task.as_mut() {
            task.abort();
            let result = task.await;
            self.task = None;
            match result {
                Ok(Ok(())) => "owned worker completed before forced cancellation".to_owned(),
                Ok(Err(error)) => format!("owned worker failed and was joined: {error}"),
                Err(error) if error.is_cancelled() => {
                    "owned worker was aborted and joined".to_owned()
                }
                Err(error) => format!("owned worker panicked and was joined: {error}"),
            }
        } else {
            "owned worker was already joined".to_owned()
        };
        let prior = self
            .graceful_close_error
            .as_ref()
            .map(|error| format!("; prior graceful close: {error}"))
            .unwrap_or_default();
        Err(format!("forced desktop media stop: {outcome}{prior}"))
    }

    /// Keep the task inside self across await, so cancellation still triggers Drop.
    /// A connected host drains its bounded local RTC close output; the viewer
    /// must keep its RTC alive after terminal confirmation until peer closure.
    pub async fn stop(&mut self) -> Result<(), String> {
        #[cfg(feature = "provider-route")]
        if self.host
            && self.task.is_some()
            && matches!(*self.state.borrow(), TransportState::Connected)
            && !*self.stop.borrow()
        {
            if !self.graceful_close_requested {
                if self
                    .commands
                    .try_send(Command::Close {
                        binding: self.binding.clone(),
                        deadline: Instant::now() + MAX_CONTROL_FLUSH_BUDGET,
                    })
                    .is_ok()
                {
                    self.graceful_close_requested = true;
                } else {
                    self.stop.send_replace(true);
                    self.graceful_close_error =
                        Some("desktop graceful close could not enter the command queue".into());
                }
            }
        } else {
            self.stop.send_replace(true);
        }
        #[cfg(not(feature = "provider-route"))]
        self.stop.send_replace(true);
        let joined = if let Some(task) = self.task.as_mut() {
            let result = task.await;
            self.task = None;
            match result {
                Ok(result) => result,
                Err(error) => Err(format!("desktop media worker did not complete: {error}")),
            }
        } else {
            Ok(())
        };
        #[cfg(feature = "provider-route")]
        if let Some(error) = self.graceful_close_error.clone() {
            return Err(match joined {
                Ok(()) => error,
                Err(join_error) => format!("{error}; worker: {join_error}"),
            });
        }
        joined
    }
}

impl Drop for TransportSession {
    fn drop(&mut self) {
        self.stop.send_replace(true);
        self.outgoing.close();
        self.incoming.close();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(feature = "provider-route")]
struct ControlFlush {
    channel_id: ChannelId,
    deadline: Instant,
    reply: oneshot::Sender<Result<(), String>>,
}

struct Worker {
    binding: BoundSession,
    host: bool,
    config: TransportConfig,
    socket: UdpSocket,
    local_addr: SocketAddr,
    #[cfg(feature = "provider-route")]
    provider: Option<ProviderDatagramIo>,
    rtc: Rtc,
    mid: Option<Mid>,
    pending: Option<SdpPendingOffer>,
    outgoing: Arc<FrameQueue>,
    incoming: Arc<FrameQueue>,
    commands: mpsc::Receiver<Command>,
    stop: watch::Receiver<bool>,
    state: watch::Sender<TransportState>,
    feedback: watch::Sender<EncoderFeedback>,
    control: mpsc::Sender<Vec<u8>>,
    control_id: Option<ChannelId>,
    #[cfg(feature = "provider-route")]
    control_flush: Option<ControlFlush>,
    #[cfg(feature = "provider-route")]
    local_close_deadline: Option<Instant>,
    connected: bool,
    needs_remote_keyframe: bool,
    connection_deadline: Instant,
    next_keyframe_request: Instant,
}

fn make_rtc(config: &TransportConfig) -> Rtc {
    let mut builder = Rtc::builder()
        .set_crypto_provider(Arc::new(str0m_rust_crypto::default_provider()))
        .clear_codecs()
        .enable_bwe(Some(Bitrate::bps(config.initial_bitrate_bps)))
        // str0m 0.25 recovers video using NACK timing, RTT, and a complete successor
        // frame; it no longer exposes a fixed reordering deadline.
        // Packet units, large enough for the maximum accepted access unit.
        .set_reordering_size_video(4096)
        .set_send_buffer_video(4096)
        .set_sctp_max_buffered_amount(MAX_CONTROL_BUFFER)
        .set_stats_interval(Some(Duration::from_secs(1)));
    builder.codec_config().add_h264(
        96.into(),
        Some(97.into()),
        true,
        config.h264_profile_level_id,
    );
    for params in builder.codec_config().iter_mut() {
        params.set_fb_pli(true);
        params.set_fb_nack(true);
        params.set_fb_transport_cc(true);
    }
    builder.build(Instant::now())
}

async fn prepare(
    binding: BoundSession,
    config: TransportConfig,
    host: bool,
) -> Result<(Worker, TransportSession), String> {
    binding.validate()?;
    config.validate()?;
    if !host && config.peer_routes.is_empty() {
        return Err("desktop viewer requires an authenticated host candidate".into());
    }
    let socket = UdpSocket::bind(config.bind_addr)
        .await
        .map_err(|_| "could not bind media socket")?;
    let local_addr = socket
        .local_addr()
        .map_err(|_| "media socket address unavailable")?;
    let rtc = make_rtc(&config);
    let outgoing = Arc::new(FrameQueue::new());
    let incoming = Arc::new(FrameQueue::new());
    let (commands, command_rx) = mpsc::channel(32);
    let (control, control_rx) = mpsc::channel(32);
    let (stop, stop_rx) = watch::channel(false);
    let (state, state_rx) = watch::channel(TransportState::Negotiating);
    let (feedback, feedback_rx) = watch::channel(EncoderFeedback::default());
    let mut worker = Worker {
        binding: binding.clone(),
        host,
        config,
        socket,
        local_addr,
        #[cfg(feature = "provider-route")]
        provider: None,
        rtc,
        mid: None,
        pending: None,
        outgoing: outgoing.clone(),
        incoming: incoming.clone(),
        commands: command_rx,
        stop: stop_rx,
        state,
        feedback,
        control,
        control_id: None,
        #[cfg(feature = "provider-route")]
        control_flush: None,
        #[cfg(feature = "provider-route")]
        local_close_deadline: None,
        connected: false,
        needs_remote_keyframe: false,
        connection_deadline: Instant::now() + CONNECT_TIMEOUT,
        next_keyframe_request: Instant::now(),
    };
    let candidate =
        Candidate::host(local_addr, "udp").map_err(|_| "invalid local media candidate")?;
    worker.rtc.add_local_candidate(candidate);
    worker.drain().await?;
    let handle = TransportSession {
        binding,
        host,
        outgoing,
        incoming,
        commands,
        stop,
        state: state_rx,
        feedback: feedback_rx,
        control: tokio::sync::Mutex::new(control_rx),
        task: None,
        #[cfg(feature = "provider-route")]
        graceful_close_requested: false,
        #[cfg(feature = "provider-route")]
        graceful_close_error: None,
        #[cfg(feature = "controller")]
        peer_stop_intent: None,
    };
    Ok((worker, handle))
}

pub async fn start_host(
    binding: BoundSession,
    config: TransportConfig,
) -> Result<(TransportSession, LocalSignal), String> {
    let (worker, handle) = prepare(binding, config, true).await?;
    start_prepared_host(worker, handle).await
}

#[cfg(feature = "provider-route")]
pub async fn start_host_with_provider(
    binding: BoundSession,
    config: TransportConfig,
    io: ProviderDatagramIo,
) -> Result<(TransportSession, LocalSignal), String> {
    if config.peer_routes.len() > 1 {
        return Err("provider media requires one authenticated peer route".into());
    }
    io.ensure_active()?;
    let (mut worker, handle) = prepare(binding, config, true).await?;
    worker.attach_provider(io);
    start_prepared_host(worker, handle).await
}

async fn start_prepared_host(
    mut worker: Worker,
    mut handle: TransportSession,
) -> Result<(TransportSession, LocalSignal), String> {
    let mut changes = worker.rtc.sdp_api();
    let mid = changes.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
    changes.add_channel(CONTROL_LABEL.to_owned());
    let (offer, pending) = changes.apply().ok_or("could not prepare desktop offer")?;
    worker.mid = Some(mid);
    worker.pending = Some(pending);
    worker.drain().await?;
    let signal = LocalSignal {
        binding: handle.binding.clone(),
        local_candidate: worker.local_addr,
        sdp: offer.to_sdp_string(),
    };
    handle.task = Some(tokio::spawn(worker.run()));
    Ok((handle, signal))
}

// str0m emits MediaAdded only after SRTP is ready, and Connected can precede
// that event. Validate the negotiated answer synchronously before admitting the
// viewer, then require the later event to describe this exact track.
fn negotiated_viewer_mid(rtc: &mut Rtc, answer: &SdpAnswer) -> Result<Mid, String> {
    let mut tracks = answer.media_lines.iter().filter(|line| line.typ.is_media());
    let track = tracks
        .next()
        .ok_or("desktop offer did not contain one supported video track")?;
    if tracks.next().is_some() {
        return Err("desktop offer did not contain one supported video track".into());
    }
    let mid = track.mid();
    let media = rtc.media(mid).ok_or("desktop video track is unavailable")?;
    if media.kind() != MediaKind::Video
        || media.direction() != Direction::RecvOnly
        || media.disabled()
    {
        return Err("desktop offer did not contain one supported video track".into());
    }
    let writer = rtc
        .writer(mid)
        .ok_or("desktop video track is unavailable")?;
    if !writer
        .payload_params()
        .any(|params| params.spec().codec == Codec::H264)
    {
        return Err("desktop H.264 format was not negotiated".into());
    }
    Ok(mid)
}

pub async fn start_viewer(
    binding: BoundSession,
    config: TransportConfig,
    authenticated_offer: &str,
) -> Result<(TransportSession, LocalSignal), String> {
    if authenticated_offer.len() > MAX_SDP_BYTES {
        return Err("desktop offer exceeds signaling limit".into());
    }
    let offer =
        SdpOffer::from_sdp_string(authenticated_offer).map_err(|_| "invalid desktop offer")?;
    let (worker, handle) = prepare(binding, config, false).await?;
    start_prepared_viewer(worker, handle, offer).await
}

#[cfg(feature = "provider-route")]
pub async fn start_viewer_with_provider(
    binding: BoundSession,
    config: TransportConfig,
    authenticated_offer: &str,
    io: ProviderDatagramIo,
) -> Result<(TransportSession, LocalSignal), String> {
    if config.peer_routes.len() != 1 {
        return Err("provider media requires one authenticated peer route".into());
    }
    if authenticated_offer.len() > MAX_SDP_BYTES {
        return Err("desktop offer exceeds signaling limit".into());
    }
    io.ensure_active()?;
    let offer =
        SdpOffer::from_sdp_string(authenticated_offer).map_err(|_| "invalid desktop offer")?;
    let (mut worker, handle) = prepare(binding, config, false).await?;
    #[cfg(feature = "controller")]
    let handle = {
        let mut handle = handle;
        handle.peer_stop_intent = Some(io.peer_stop_intent.clone());
        handle
    };
    worker.attach_provider(io);
    start_prepared_viewer(worker, handle, offer).await
}

async fn start_prepared_viewer(
    mut worker: Worker,
    mut handle: TransportSession,
    offer: SdpOffer,
) -> Result<(TransportSession, LocalSignal), String> {
    let answer = worker
        .rtc
        .sdp_api()
        .accept_offer(offer)
        .map_err(|_| "desktop offer is incompatible")?;
    worker.mid = Some(negotiated_viewer_mid(&mut worker.rtc, &answer)?);
    worker.drain().await?;
    let signal = LocalSignal {
        binding: handle.binding.clone(),
        local_candidate: worker.local_addr,
        sdp: answer.to_sdp_string(),
    };
    handle.task = Some(tokio::spawn(worker.run()));
    Ok((handle, signal))
}

impl Worker {
    #[cfg(feature = "provider-route")]
    fn attach_provider(&mut self, io: ProviderDatagramIo) {
        self.provider = Some(io);
        self.feedback.send_modify(|feedback| {
            feedback.route_mode = TransportRouteMode::ProviderOrderedDatagram;
        });
    }

    fn uses_udp(&self) -> bool {
        #[cfg(feature = "provider-route")]
        {
            self.provider.is_none()
        }
        #[cfg(not(feature = "provider-route"))]
        {
            true
        }
    }

    fn accepts_peer_route_count(&self, _routes: &[SocketAddr]) -> bool {
        #[cfg(feature = "provider-route")]
        if self.provider.is_some() {
            return _routes.len() == 1;
        }
        true
    }

    // Called only after draining all currently ready RTC output/events. A
    // closed/error channel must not turn buffered_amount's fallback zero into
    // success. Pinned str0m 0.25.0 / sctp-proto 0.10.9 retain reliable bytes until
    // SCTP acknowledgement; this still says nothing about application handling.
    #[cfg(feature = "provider-route")]
    fn poll_control_flush(&mut self) {
        let Some(flush) = self.control_flush.as_ref() else {
            return;
        };
        if flush.reply.is_closed() {
            self.control_flush = None;
            return;
        }
        let outcome: Option<Result<(), String>> = if Instant::now() >= flush.deadline {
            Some(Err("desktop control flush timed out".into()))
        } else if !self.connected || self.control_id != Some(flush.channel_id) {
            Some(Err("desktop control channel changed during flush".into()))
        } else if let Some(mut channel) = self.rtc.channel(flush.channel_id) {
            if !channel
                .config()
                .is_some_and(|config| config.ordered && config.reliability == Reliability::Reliable)
            {
                Some(Err(
                    "desktop control flush requires a live reliable ordered channel".into(),
                ))
            } else if channel.buffered_amount() == 0 {
                Some(Ok(()))
            } else {
                None
            }
        } else {
            Some(Err("desktop control channel closed during flush".into()))
        };
        if let Some(outcome) = outcome
            && let Some(flush) = self.control_flush.take()
        {
            let _ = flush.reply.send(outcome);
        }
    }

    fn encoder_keyframe(&self) {
        if self.outgoing.is_closed() {
            return;
        }
        self.feedback.send_modify(|feedback| {
            feedback.keyframe_requests = feedback.keyframe_requests.saturating_add(1);
        });
    }

    fn request_remote_keyframe(&mut self) -> Result<(), String> {
        let mid = self.mid.ok_or("desktop video track is unavailable")?;
        let mut writer = self
            .rtc
            .writer(mid)
            .ok_or("desktop video feedback is unavailable")?;
        if writer.is_request_keyframe_possible(KeyframeRequestKind::Pli) {
            writer
                .request_keyframe(None, KeyframeRequestKind::Pli)
                .map_err(|_| "could not request desktop keyframe")?;
            self.needs_remote_keyframe = false;
            self.next_keyframe_request = Instant::now() + Duration::from_millis(250);
        } else if self.connected {
            return Err("desktop peer did not negotiate keyframe recovery".into());
        }
        Ok(())
    }

    async fn drain(&mut self) -> Result<Instant, String> {
        loop {
            if *self.stop.borrow() {
                return Ok(Instant::now());
            }
            #[cfg(feature = "provider-route")]
            if let Some(provider) = &self.provider
                && let Err(error) = provider.ensure_active()
            {
                if *self.stop.borrow() {
                    return Ok(Instant::now());
                }
                return Err(error);
            }
            #[cfg(feature = "provider-route")]
            if self
                .local_close_deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                return Err("desktop local RTC close drain timed out".into());
            }
            match self
                .rtc
                .poll_output()
                .map_err(|_| "desktop media engine failed")?
            {
                Output::Timeout(deadline) => {
                    if self.host {
                        let snapshot = self.mid.and_then(|mid| {
                            let mut direct = self.rtc.direct_api();
                            let stream = direct.stream_tx_by_mid(mid, None)?;
                            let queue = stream.queue_info()?;
                            Some((
                                queue.created_at(),
                                queue.byte_size(),
                                queue.packet_count(),
                                queue.first_unsent(),
                            ))
                        });
                        if let Some((created_at, bytes, packets, first_unsent)) = snapshot {
                            // Read cached public data only. Existing host tick publishes metrics;
                            // diagnostics do not add feedback wakeups or pacer updates.
                            self.feedback.send_if_modified(|feedback| {
                                feedback.diagnostics.observe_queue(
                                    created_at,
                                    bytes,
                                    packets,
                                    first_unsent,
                                );
                                false
                            });
                        }
                    }
                    return Ok(deadline);
                }
                Output::Transmit(transmit) => {
                    if !self.config.peer_routes.contains(&transmit.destination) {
                        continue;
                    }
                    #[cfg(feature = "provider-route")]
                    if let Some(provider) = &self.provider {
                        match provider.try_send(&transmit.contents) {
                            Ok(true) => {}
                            Ok(false) => self.feedback.send_modify(|feedback| {
                                feedback.dropped_provider_packets =
                                    feedback.dropped_provider_packets.saturating_add(1);
                            }),
                            Err(error) => {
                                if *self.stop.borrow() {
                                    return Ok(Instant::now());
                                }
                                return Err(error);
                            }
                        }
                        continue;
                    }
                    let send = self
                        .socket
                        .send_to(&transmit.contents, transmit.destination);
                    tokio::select! {
                        _ = self.stop.changed() => return Ok(Instant::now()),
                        result = tokio::time::timeout(MAX_SEND_WAIT, send) => {
                            let bytes = result.map_err(|_| "desktop media send timed out")?
                                .map_err(|_| "desktop media send failed")?;
                            if bytes != transmit.contents.len() {
                                return Err("desktop media datagram was incomplete".into());
                            }
                        }
                    }
                }
                Output::Event(event) => match event {
                    Event::Connected => {
                        let mid = self.mid.ok_or("desktop video track was not negotiated")?;
                        let writer = self
                            .rtc
                            .writer(mid)
                            .ok_or("desktop video track is unavailable")?;
                        if !writer
                            .payload_params()
                            .any(|params| params.spec().codec == Codec::H264)
                        {
                            return Err("desktop H.264 format was not negotiated".into());
                        }
                        self.connected = true;
                        self.state.send_replace(TransportState::Connected);
                        if self.host {
                            self.outgoing.break_chain()?;
                        } else {
                            self.needs_remote_keyframe = true;
                        }
                    }
                    Event::Closed => {
                        #[cfg(feature = "provider-route")]
                        if self.local_close_deadline.is_some() {
                            // A local Rtc::close still owns pending close output.
                            // Keep polling it rather than dropping that output.
                            continue;
                        }
                        // str0m also emits this for SCTP association loss. Keep
                        // the failure diagnostic instead of inferring clean intent.
                        return Err("desktop media connection closed".into());
                    }
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        return Err("desktop media connection closed".into());
                    }
                    Event::MediaAdded(media) => {
                        if media.kind != MediaKind::Video {
                            return Err("unexpected desktop media track".into());
                        }
                        if self.host {
                            if self.mid != Some(media.mid) || media.direction != Direction::SendOnly
                            {
                                return Err("unexpected desktop host track".into());
                            }
                        } else {
                            if self.mid != Some(media.mid) || media.direction != Direction::RecvOnly
                            {
                                return Err("unexpected desktop viewer track".into());
                            }
                        }
                    }
                    Event::MediaData(media) => {
                        if self.host
                            || self.mid != Some(media.mid)
                            || media.params.spec().codec != Codec::H264
                        {
                            return Err("unexpected desktop media format".into());
                        }
                        let keyframe = media.is_keyframe();
                        let result = self.incoming.push(
                            QueuedFrame {
                                data: media.data,
                                timestamp_90khz: media.time.rebase(Frequency::NINETY_KHZ).numer(),
                                keyframe,
                                reset_decoder: false,
                                observed_at: Instant::now(),
                                queued_at: None,
                            },
                            !media.contiguous,
                        )?;
                        let requested = self.incoming.take_keyframe_request()?;
                        if requested {
                            self.needs_remote_keyframe = true;
                        }
                        if keyframe && result == SubmitResult::Queued {
                            self.needs_remote_keyframe = false;
                        }
                        if result == SubmitResult::Closed {
                            return Ok(Instant::now());
                        }
                        self.feedback.send_modify(|feedback| {
                            feedback.received_frames = feedback.received_frames.saturating_add(1);
                            feedback.dropped_frames = self.incoming.dropped();
                        });
                    }
                    Event::KeyframeRequest(_) if self.host => self.encoder_keyframe(),
                    Event::ChannelOpen(id, label) => {
                        if label != CONTROL_LABEL || self.control_id.is_some() {
                            return Err("unexpected desktop control channel".into());
                        }
                        let channel = self
                            .rtc
                            .channel(id)
                            .ok_or("desktop control channel is unavailable")?;
                        let config = channel
                            .config()
                            .ok_or("desktop control negotiation is incomplete")?;
                        if !config.ordered || config.reliability != Reliability::Reliable {
                            return Err("desktop control requires reliable ordered delivery".into());
                        }
                        self.control_id = Some(id);
                        self.feedback
                            .send_modify(|feedback| feedback.control_ready = true);
                    }
                    Event::ChannelData(data) => {
                        if self.control_id != Some(data.id)
                            || !data.binary
                            || data.data.is_empty()
                            || data.data.len() > MAX_CONTROL_BYTES
                        {
                            return Err("invalid desktop control message".into());
                        }
                        self.control
                            .try_send(data.data)
                            .map_err(|_| "desktop control receiver is full or closed")?;
                    }
                    Event::ChannelClose(id) if self.control_id == Some(id) => {
                        #[cfg(feature = "provider-route")]
                        if self.local_close_deadline.is_some() {
                            continue;
                        }
                        return Err("desktop control channel closed".into());
                    }
                    Event::MediaEgressStats(stats)
                        if self.host && self.mid == Some(stats.mid) && stats.rid.is_none() =>
                    {
                        self.feedback.send_if_modified(|feedback| {
                            feedback.diagnostics.observe_egress(&stats);
                            false
                        });
                    }
                    Event::EgressBitrateEstimate(estimate) if self.host => {
                        let bitrate = match estimate {
                            BweKind::Twcc { estimate, .. } | BweKind::Remb { estimate, .. } => {
                                Some(estimate.as_u64())
                            }
                            _ => None,
                        };
                        if let Some(bitrate) = bitrate {
                            self.feedback.send_modify(|feedback| {
                                feedback.bitrate_bps =
                                    Some(bitrate.min(self.config.initial_bitrate_bps));
                            });
                        }
                    }
                    _ => {}
                },
            }
        }
    }

    async fn run(mut self) -> Result<(), String> {
        let result = self.run_inner().await;
        self.outgoing.close();
        self.incoming.close();
        self.state.send_replace(match &result {
            Ok(()) => TransportState::Closed,
            Err(error) => TransportState::Failed(error.clone()),
        });
        result
    }

    async fn run_inner(&mut self) -> Result<(), String> {
        let mut datagram = vec![0u8; 65_536];
        loop {
            let deadline = self.drain().await?;
            if *self.stop.borrow() {
                return Ok(());
            }
            #[cfg(feature = "provider-route")]
            if let Some(close_deadline) = self.local_close_deadline {
                if !self.rtc.is_alive() {
                    return Ok(());
                }
                if Instant::now() >= close_deadline {
                    return Err("desktop local RTC close drain timed out".into());
                }
            }
            #[cfg(feature = "provider-route")]
            self.poll_control_flush();
            if Instant::now() >= self.connection_deadline
                && (!self.connected || self.control_id.is_none())
            {
                return Err(if self.connected {
                    "desktop control channel timed out".into()
                } else {
                    "desktop media connection timed out".into()
                });
            }
            if self.connected && !self.host && self.incoming.waiting_for_keyframe() {
                self.needs_remote_keyframe = true;
            }
            if self.connected
                && self.needs_remote_keyframe
                && Instant::now() >= self.next_keyframe_request
            {
                self.request_remote_keyframe()?;
                continue;
            }
            if self.host && self.outgoing.take_keyframe_request()? {
                self.encoder_keyframe();
            }
            let mut wake = if self.connected && self.control_id.is_some() {
                deadline
            } else {
                deadline.min(self.connection_deadline)
            };
            if self.connected && self.needs_remote_keyframe {
                wake = wake.min(self.next_keyframe_request);
            }
            #[cfg(feature = "provider-route")]
            if let Some(flush) = &self.control_flush {
                wake = wake.min(flush.deadline);
            }
            #[cfg(feature = "provider-route")]
            if let Some(close_deadline) = self.local_close_deadline {
                wake = wake.min(close_deadline);
            }
            if Instant::now() >= wake {
                self.rtc
                    .handle_input(Input::Timeout(Instant::now()))
                    .map_err(|_| "desktop media timeout failed")?;
                continue;
            }
            #[cfg(feature = "provider-route")]
            let closing_locally = self.local_close_deadline.is_some();
            #[cfg(not(feature = "provider-route"))]
            let closing_locally = false;
            let uses_udp = self.uses_udp();
            #[cfg(feature = "provider-route")]
            let provider_peer = if self.provider.is_some() && (!self.host || self.pending.is_none())
            {
                match self.config.peer_routes.as_slice() {
                    [] => None,
                    [peer] => Some(*peer),
                    _ => return Err("provider media peer route changed".into()),
                }
            } else {
                None
            };
            #[cfg(not(feature = "provider-route"))]
            let provider_peer: Option<SocketAddr> = None;
            #[cfg(feature = "provider-route")]
            let (provider_inbound, provider_failure) = match self.provider.as_mut() {
                Some(provider) => (Some(&mut provider.inbound), Some(&mut provider.failure)),
                None => (None, None),
            };
            tokio::select! {
                _ = self.stop.changed() => {
                    if *self.stop.borrow() { return Ok(()); }
                }
                error = async {
                    #[cfg(feature = "provider-route")]
                    { provider_route_failed(provider_failure).await }
                    #[cfg(not(feature = "provider-route"))]
                    { std::future::pending::<String>().await }
                }, if !uses_udp => {
                    if *self.stop.borrow() { return Ok(()); }
                    return Err(error);
                }
                packet = async {
                    #[cfg(feature = "provider-route")]
                    { receive_provider_packet(provider_inbound).await }
                    #[cfg(not(feature = "provider-route"))]
                    { std::future::pending::<Option<Vec<u8>>>().await }
                }, if provider_peer.is_some() => {
                    #[cfg(feature = "provider-route")]
                    {
                        if *self.stop.borrow() { return Ok(()); }
                        let packet = packet.ok_or("provider datagram receiver closed")?;
                        validate_provider_packet(&packet)?;
                        let source = provider_peer.ok_or("provider media peer route is absent")?;
                        let Ok(contents) = packet.as_slice().try_into() else { continue; };
                        self.rtc.handle_input(Input::Receive(
                            Instant::now(),
                            Receive { proto: Protocol::Udp, source, destination: self.local_addr, contents },
                        )).map_err(|_| "provider media packet was rejected")?;
                    }
                    #[cfg(not(feature = "provider-route"))]
                    { let _ = packet; }
                }
                command = self.commands.recv(), if !closing_locally => {
                    let Some(command) = command else { return Ok(()); };
                    match command {
                        #[cfg(feature = "provider-route")]
                        Command::Close { binding, deadline } => {
                            if binding != self.binding { return Err("desktop session was replaced".into()); }
                            if deadline <= Instant::now() { return Err("desktop local RTC close drain timed out".into()); }
                            self.outgoing.close();
                            self.feedback.send_modify(|feedback| feedback.control_ready = false);
                            self.local_close_deadline = Some(deadline);
                            self.rtc.close().map_err(|_| "desktop local RTC close failed")?;
                        }
                        #[cfg(feature = "provider-route")]
                        Command::FlushControl { binding, deadline, reply } => {
                            if binding != self.binding {
                                let _ = reply.send(Err("desktop session was replaced".into()));
                            } else if deadline <= Instant::now() {
                                let _ = reply.send(Err("desktop control flush timed out".into()));
                            } else if self.control_flush.is_some() {
                                let _ = reply.send(Err("desktop control flush is already pending".into()));
                            } else if let Some(channel_id) = self.control_id.filter(|_| self.connected) {
                                self.control_flush = Some(ControlFlush { channel_id, deadline, reply });
                            } else {
                                let _ = reply.send(Err("desktop control channel is unavailable for flush".into()));
                            }
                        }
                        Command::Answer { binding, answer, peer_routes, reply } => {
                            let result = if binding != self.binding {
                                Err("desktop session was replaced".into())
                            } else if !self.accepts_peer_route_count(&peer_routes) {
                                Err("provider media requires one authenticated peer route".into())
                            } else if let Some(pending) = self.pending.take() {
                                self.config.peer_routes = peer_routes;
                                match self.config.validate() {
                                    Ok(()) => self.rtc.sdp_api().accept_answer(pending, answer)
                                        .map_err(|_| "desktop answer is incompatible".into()),
                                    Err(error) => Err(error),
                                }
                            } else {
                                Err("desktop answer already consumed".into())
                            };
                            let failed = result.is_err();
                            let _ = reply.send(result);
                            if failed { return Err("desktop answer was rejected".into()); }
                        }
                        Command::RequestKeyframe { binding } => {
                            if binding != self.binding { return Err("desktop session was replaced".into()); }
                            self.incoming.break_chain()?;
                            self.needs_remote_keyframe = true;
                        }
                        Command::Control { binding, payload } => {
                            if binding != self.binding { return Err("desktop session was replaced".into()); }
                            let id = self.control_id.ok_or("desktop control channel is unavailable")?;
                            let mut channel = self.rtc.channel(id).ok_or("desktop control channel closed")?;
                            if channel.buffered_amount().saturating_add(payload.len()) > MAX_CONTROL_BUFFER
                                || !channel.write(true, &payload).map_err(|_| "desktop control send failed")?
                            {
                                return Err("desktop control channel is backpressured".into());
                            }
                        }
                    }
                }
                packet = self.socket.recv_from(&mut datagram), if uses_udp => {
                    let (size, source) = packet.map_err(|_| "desktop media receive failed")?;
                    if !self.config.peer_routes.contains(&source) { continue; }
                    let Ok(contents) = datagram[..size].try_into() else { continue; };
                    self.rtc.handle_input(Input::Receive(
                        Instant::now(),
                        Receive { proto: Protocol::Udp, source, destination: self.local_addr, contents },
                    )).map_err(|_| "desktop media packet was rejected")?;
                }
                ready = self.outgoing.ready(), if self.host && self.connected && !self.outgoing.is_closed() => {
                    ready?;
                    if self.outgoing.take_keyframe_request()? { self.encoder_keyframe(); }
                    let Some(frame) = self.outgoing.pop()? else { continue; };
                    let send_queue_age = frame.queued_at
                        .and_then(|queued_at| Instant::now().checked_duration_since(queued_at));
                    let mid = self.mid.ok_or("desktop media track is missing")?;
                    let writer = self.rtc.writer(mid).ok_or("desktop media writer is unavailable")?;
                    let pt = writer.payload_params()
                        .find(|params| params.spec().codec == Codec::H264)
                        .map(|params| params.pt())
                        .ok_or("desktop H.264 format was not negotiated")?;
                    writer.write(pt, frame.observed_at, MediaTime::from_90khz(frame.timestamp_90khz), frame.data)
                        .map_err(|_| "desktop frame could not be packetized")?;
                    self.feedback.send_modify(|feedback| {
                        feedback.sent_frames = feedback.sent_frames.saturating_add(1);
                        feedback.dropped_frames = self.outgoing.dropped();
                        feedback.last_send_queue_age = send_queue_age;
                    });
                }
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(wake)) => {
                    self.rtc.handle_input(Input::Timeout(Instant::now()))
                        .map_err(|_| "desktop media timeout failed")?;
                }
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.outgoing.close();
        self.incoming.close();
        self.feedback
            .send_modify(|feedback| feedback.control_ready = false);
        let active = matches!(
            *self.state.borrow(),
            TransportState::Negotiating | TransportState::Connected
        );
        if active {
            self.state.send_replace(TransportState::Failed(
                "desktop media worker ended unexpectedly".into(),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn negotiated_answer_fixture(
        video_tracks: usize,
        direction: Direction,
        vp8_only: bool,
    ) -> (Rtc, SdpAnswer) {
        let config = TransportConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            peer_routes: vec![],
            h264_profile_level_id: 0x42e01f,
            initial_bitrate_bps: 2_000_000,
        };
        let mut sender = if vp8_only {
            Rtc::builder()
                .set_crypto_provider(Arc::new(str0m_rust_crypto::default_provider()))
                .clear_codecs()
                .enable_vp8(true)
                .build(Instant::now())
        } else {
            make_rtc(&config)
        };
        let mut changes = sender.sdp_api();
        for _ in 0..video_tracks {
            changes.add_media(MediaKind::Video, direction, None, None, None);
        }
        changes.add_channel(CONTROL_LABEL.to_owned());
        let (offer, _pending) = changes.apply().unwrap();
        let offer = SdpOffer::from_sdp_string(&offer.to_sdp_string()).unwrap();
        let mut viewer = make_rtc(&config);
        let answer = viewer.sdp_api().accept_offer(offer).unwrap();
        (viewer, answer)
    }

    #[test]
    fn negotiated_viewer_mid_is_validated_before_connection() {
        let (mut viewer, answer) = negotiated_answer_fixture(1, Direction::SendOnly, false);
        assert!(!viewer.is_connected());
        let mid = negotiated_viewer_mid(&mut viewer, &answer).unwrap();
        let media = viewer.media(mid).unwrap();
        assert_eq!(media.kind(), MediaKind::Video);
        assert_eq!(media.direction(), Direction::RecvOnly);
        assert!(!media.disabled());
        assert!(!viewer.is_connected());
    }

    #[test]
    fn viewer_admission_rejects_missing_extra_reversed_and_unsupported_video() {
        for (tracks, direction, vp8_only) in [
            (0, Direction::SendOnly, false),
            (2, Direction::SendOnly, false),
            (1, Direction::RecvOnly, false),
            (1, Direction::SendOnly, true),
        ] {
            let (mut viewer, answer) = negotiated_answer_fixture(tracks, direction, vp8_only);
            assert!(!viewer.is_connected());
            assert!(
                negotiated_viewer_mid(&mut viewer, &answer).is_err(),
                "unexpected admission: tracks={tracks}, direction={direction:?}, vp8_only={vp8_only}"
            );
        }
    }

    fn frame(keyframe: bool, bytes: usize) -> QueuedFrame {
        QueuedFrame {
            data: vec![0u8; bytes].into(),
            timestamp_90khz: 0,
            keyframe,
            reset_decoder: false,
            observed_at: Instant::now(),
            queued_at: None,
        }
    }

    #[test]
    fn queue_admission_preserves_old_media_observation() {
        let queue = FrameQueue::new();
        let captured_at = Instant::now()
            .checked_sub(Duration::from_secs(60))
            .expect("local clock cannot represent the old capture fixture");
        for timestamp in [9_000, 12_000] {
            let mut static_frame = frame(true, 10);
            static_frame.observed_at = captured_at;
            static_frame.timestamp_90khz = timestamp;
            let before_admission = Instant::now();
            assert_eq!(
                queue.push(static_frame, false).unwrap(),
                SubmitResult::Queued
            );
            let after_admission = Instant::now();
            let queued = queue.pop().unwrap().unwrap();
            assert_eq!(
                queued.observed_at, captured_at,
                "capture clock was replaced"
            );
            assert_eq!(
                queued.timestamp_90khz, timestamp,
                "media timestamp was replaced"
            );
            let admitted_at = queued
                .queued_at
                .expect("accepted frame lacks admission time");
            assert!(admitted_at >= before_admission && admitted_at <= after_admission);
        }
    }

    #[test]
    fn encoded_overflow_discards_reference_chain_until_keyframe() {
        let queue = FrameQueue::new();
        assert_eq!(
            queue.push(frame(true, 10), false).unwrap(),
            SubmitResult::Queued
        );
        assert_eq!(
            queue.push(frame(false, 10), false).unwrap(),
            SubmitResult::Queued
        );
        assert_eq!(
            queue.push(frame(false, 10), false).unwrap(),
            SubmitResult::NeedKeyframe
        );
        assert!(queue.pop().unwrap().is_none());
        assert_eq!(
            queue.push(frame(false, 10), false).unwrap(),
            SubmitResult::NeedKeyframe
        );
        assert_eq!(
            queue.push(frame(true, 10), false).unwrap(),
            SubmitResult::Queued
        );
        assert!(queue.pop().unwrap().unwrap().reset_decoder);
    }

    #[test]
    fn discontinuity_never_delivers_delta_to_reset_decoder() {
        let queue = FrameQueue::new();
        queue.push(frame(true, 10), false).unwrap();
        queue.pop().unwrap();
        assert_eq!(
            queue.push(frame(false, 10), true).unwrap(),
            SubmitResult::NeedKeyframe
        );
        assert!(queue.pop().unwrap().is_none());
        queue.push(frame(true, 10), false).unwrap();
        assert!(queue.pop().unwrap().unwrap().reset_decoder);
    }

    #[test]
    fn oversized_frame_breaks_chain_without_retention() {
        let queue = FrameQueue::new();
        queue.push(frame(true, 10), false).unwrap();
        assert!(
            queue
                .push(frame(false, MAX_ACCESS_UNIT + 1), false)
                .is_err()
        );
        assert!(queue.pop().unwrap().is_none());
        assert_eq!(
            queue.push(frame(false, 10), false).unwrap(),
            SubmitResult::NeedKeyframe
        );
    }

    #[tokio::test]
    async fn closed_frame_queue_finishes_waiter() {
        let queue = Arc::new(FrameQueue::new());
        let task_queue = queue.clone();
        let task = tokio::spawn(async move { task_queue.receive().await });
        queue.close();
        assert!(task.await.unwrap().unwrap().is_none());
        assert_eq!(
            queue.push(frame(true, 10), false).unwrap(),
            SubmitResult::Closed
        );
    }

    #[tokio::test]
    async fn owned_udp_pair_rejects_mismatched_dtls_fingerprint_and_joins() {
        let host_binding = BoundSession {
            local_account: "fingerprint-host".into(),
            remote_account: "fingerprint-viewer".into(),
            session_id: "fingerprint-regression".into(),
            generation: 1,
        };
        let viewer_binding = BoundSession {
            local_account: host_binding.remote_account.clone(),
            remote_account: host_binding.local_account.clone(),
            ..host_binding.clone()
        };
        let config = |peer_routes| TransportConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            peer_routes,
            h264_profile_level_id: 0x42e01f,
            initial_bitrate_bps: 2_000_000,
        };
        let (mut host, offer) = start_host(host_binding.clone(), config(vec![]))
            .await
            .unwrap();
        let viewer_start = start_viewer(
            viewer_binding,
            config(vec![offer.local_candidate]),
            &offer.sdp,
        )
        .await;
        let (mut viewer, answer) = match viewer_start {
            Ok(value) => value,
            Err(error) => {
                let joined = host.stop().await;
                assert!(host.task.is_none(), "host worker did not join: {joined:?}");
                panic!("viewer setup failed: {error}; host cleanup: {joined:?}");
            }
        };
        let outcome = tokio::time::timeout(Duration::from_secs(8), async {
            // Keep SDP and digest syntax valid, but bind the real DTLS peer to a
            // different certificate. A parser rejection would not test DTLS.
            let mut changed = 0;
            let mut tampered = String::new();
            for line in answer.sdp.lines() {
                if let Some(digest) = line.strip_prefix("a=fingerprint:sha-256 ") {
                    if !digest.is_ascii() || digest.len() != 95 {
                        return Err("unexpected generated SHA-256 fingerprint".to_owned());
                    }
                    tampered.push_str("a=fingerprint:sha-256 ");
                    tampered.push(if digest.starts_with('0') { '1' } else { '0' });
                    tampered.push_str(&digest[1..]);
                    changed += 1;
                } else {
                    tampered.push_str(line);
                }
                tampered.push_str("\r\n");
            }
            if changed == 0 {
                return Err("answer did not contain a SHA-256 fingerprint".to_owned());
            }
            host.apply_answer(&host_binding, &tampered, vec![answer.local_candidate])
                .await?;
            let mut state = host.state();
            loop {
                match &*state.borrow() {
                    TransportState::Failed(error) => return Ok(error.clone()),
                    TransportState::Connected => {
                        return Err("DTLS admitted a mismatched certificate".to_owned());
                    }
                    TransportState::Closed => {
                        return Err("DTLS mismatch became a clean close".to_owned());
                    }
                    TransportState::Negotiating => {}
                }
                state.changed().await.map_err(|_| "host state closed")?;
            }
        })
        .await;
        let control_ready = host.encoder_feedback().borrow().control_ready;
        let control_rejected = host.send_control(&host_binding, vec![1]).is_err();
        let viewer_stop = viewer.stop().await;
        let host_stop = host.stop().await;
        assert!(host.task.is_none() && viewer.task.is_none());
        let failure = outcome
            .expect("DTLS mismatch timed out")
            .expect("DTLS mismatch was not rejected");
        // Fingerprint verification fails while polling the engine, after the
        // syntactically valid answer was accepted, rather than on timeout.
        assert_eq!(failure, "desktop media engine failed");
        assert!(!control_ready && control_rejected);
        assert_eq!(host_stop, Err(failure));
        match viewer.state().borrow().clone() {
            TransportState::Closed => assert_eq!(viewer_stop, Ok(())),
            TransportState::Failed(error) => assert_eq!(viewer_stop, Err(error)),
            state => panic!("viewer remained nonterminal after join: {state:?}"),
        }
    }

    #[tokio::test]
    async fn owned_udp_pair_preserves_media_and_ordered_control() {
        let host_binding = BoundSession {
            local_account: "owned-host".into(),
            remote_account: "owned-viewer".into(),
            session_id: "transport-regression".into(),
            generation: 1,
        };
        let viewer_binding = BoundSession {
            local_account: host_binding.remote_account.clone(),
            remote_account: host_binding.local_account.clone(),
            ..host_binding.clone()
        };
        let config = |peer_routes| TransportConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            peer_routes,
            h264_profile_level_id: 0x42e01f,
            initial_bitrate_bps: 2_000_000,
        };
        let (mut host, offer) = start_host(host_binding.clone(), config(vec![]))
            .await
            .unwrap();
        let viewer_start = start_viewer(
            viewer_binding.clone(),
            config(vec![offer.local_candidate]),
            &offer.sdp,
        )
        .await;
        let (mut viewer, answer) = match viewer_start {
            Ok(value) => value,
            Err(error) => {
                let _ = host.stop().await;
                panic!("viewer setup failed: {error}");
            }
        };
        let outcome = tokio::time::timeout(Duration::from_secs(8), async {
            host.apply_answer(&host_binding, &answer.sdp, vec![answer.local_candidate])
                .await?;
            let mut host_feedback = host.encoder_feedback();
            let mut viewer_feedback = viewer.encoder_feedback();
            while !host_feedback.borrow().control_ready {
                host_feedback
                    .changed()
                    .await
                    .map_err(|_| "host feedback closed")?;
            }
            while !viewer_feedback.borrow().control_ready {
                viewer_feedback
                    .changed()
                    .await
                    .map_err(|_| "viewer feedback closed")?;
            }
            for value in 1u8..=3 {
                viewer.send_control(&viewer_binding, vec![value])?;
                if host.next_control().await != Some(vec![value]) {
                    return Err("ordered control payload changed".to_owned());
                }
            }
            let mut stale = viewer_binding.clone();
            stale.generation += 1;
            if viewer.send_control(&stale, vec![4]).is_ok() {
                return Err("stale stream generation admitted".to_owned());
            }
            // This NAL exercises packetization/depacketization byte preservation;
            // it is deliberately not a decoder or visible-frame qualification.
            let payload: Arc<[u8]> = vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21].into();
            let now = Instant::now();
            host.submit_h264(
                &host_binding,
                EncodedFrame {
                    binding: host_binding.clone(),
                    bytes: payload.clone(),
                    pts90k: 9_000,
                    keyframe: true,
                    captured_at: now,
                    encoded_at: now,
                },
            )?;
            let received = viewer
                .next_frame()
                .await?
                .ok_or("viewer ended before media")?;
            if received.bytes.as_ref() != payload.as_ref()
                || !received.keyframe
                || !received.reset_decoder
            {
                return Err("H.264 transport payload or recovery flag changed".to_owned());
            }
            Ok::<(), String>(())
        })
        .await;
        let viewer_stop = viewer.stop().await;
        let host_stop = host.stop().await;
        assert!(outcome.is_ok(), "owned UDP transport timed out");
        assert!(outcome.unwrap().is_ok());
        assert!(viewer_stop.is_ok());
        assert!(host_stop.is_ok());
        assert!(host.task.is_none() && viewer.task.is_none());
    }
}

#[cfg(all(test, feature = "provider-route"))]
mod provider_tests {
    use super::*;

    type ProviderIoFixture = (
        ProviderDatagramIo,
        mpsc::Receiver<Vec<u8>>,
        mpsc::Sender<Vec<u8>>,
        watch::Sender<Option<String>>,
    );

    fn provider_io(capacity: usize) -> ProviderIoFixture {
        let (outbound, receive_outbound) = mpsc::channel(capacity);
        let (send_inbound, inbound) = mpsc::channel(capacity);
        let (failure_tx, failure) = watch::channel(None);
        (
            ProviderDatagramIo {
                outbound,
                inbound,
                failure,
                peer_stop_intent: PeerStopIntent::default(),
            },
            receive_outbound,
            send_inbound,
            failure_tx,
        )
    }

    fn binding() -> BoundSession {
        BoundSession {
            local_account: "owned-provider-host".into(),
            remote_account: "owned-provider-viewer".into(),
            session_id: "provider-media-regression".into(),
            generation: 1,
        }
    }

    fn config(peer_routes: Vec<SocketAddr>) -> TransportConfig {
        TransportConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            peer_routes,
            h264_profile_level_id: 0x42e01f,
            initial_bitrate_bps: 2_000_000,
        }
    }

    // A timed-out graceful stop remains a failed check. Join the owned aborted
    // worker before assertions so even failed regressions do not leave work live.
    async fn stop_and_join(session: &mut TransportSession) -> Result<(), String> {
        match tokio::time::timeout(Duration::from_secs(2), session.stop()).await {
            Ok(result) => result,
            Err(error) => {
                let cleanup = session.abort_and_join().await;
                Err(format!(
                    "graceful stop timed out: {error}; cleanup: {cleanup:?}"
                ))
            }
        }
    }

    #[tokio::test]
    async fn retained_terminal_control_survives_close_without_opening_input_gate() {
        let (worker, session) = prepare(binding(), config(vec![]), true).await.unwrap();
        worker.control.try_send(vec![1]).unwrap();
        worker.control.try_send(vec![2, 3]).unwrap();
        worker.state.send_replace(TransportState::Closed);
        assert_eq!(
            session.next_control().await,
            None,
            "ordinary input gate reopened"
        );
        assert_eq!(session.next_retained_control().await, Some(vec![2, 3]));
        drop(worker);
        assert_eq!(session.next_retained_control().await, None);
        assert!(session.task.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_close_admission_failure_survives_retry_and_forced_join() {
        // Exercise cancellation and owned task bookkeeping only. This fixture
        // does not run RTC or claim a connected peer.
        let (worker, mut session) = prepare(binding(), config(vec![]), true).await.unwrap();
        worker.state.send_replace(TransportState::Connected);
        for _ in 0..32 {
            assert!(
                session
                    .commands
                    .try_send(Command::Control {
                        binding: binding(),
                        payload: vec![1],
                    })
                    .is_ok()
            );
        }
        let mut stop = worker.stop.clone();
        session.task = Some(tokio::spawn(async move {
            while !*stop.borrow_and_update() {
                stop.changed()
                    .await
                    .map_err(|_| "fixture stop watch closed".to_owned())?;
            }
            Ok(())
        }));
        // The current-thread runtime cannot run the spawned fixture until this
        // poll returns, so cancellation deterministically precedes its join.
        let first_poll = {
            let mut first_stop = Box::pin(session.stop());
            std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(first_stop.as_mut(), cx))
            })
            .await
        };
        let retried = stop_and_join(&mut session).await;
        let forced = session.abort_and_join().await;
        drop(worker);
        assert!(
            first_poll.is_pending(),
            "unexpected first stop: {first_poll:?}"
        );
        assert!(
            matches!(&retried, Err(error) if error ==
            "desktop graceful close could not enter the command queue"),
            "retry lost the original admission failure: {retried:?}"
        );
        assert!(
            matches!(&forced, Err(error) if error.contains(
            "prior graceful close: desktop graceful close could not enter the command queue")),
            "forced cleanup lost the original admission failure: {forced:?}"
        );
        assert!(session.task.is_none());
    }

    #[tokio::test]
    async fn flush_budget_includes_waiting_for_command_admission() {
        // Only the command-queue deadline is under test; no connected peer is
        // claimed by this deliberately unpolled worker fixture.
        let (worker, session) = prepare(binding(), config(vec![]), true).await.unwrap();
        worker.state.send_replace(TransportState::Connected);
        worker
            .feedback
            .send_modify(|feedback| feedback.control_ready = true);
        for _ in 0..32 {
            assert!(
                session
                    .commands
                    .try_send(Command::Control {
                        binding: binding(),
                        payload: vec![1],
                    })
                    .is_ok()
            );
        }
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            session.flush_control(&binding(), Duration::from_millis(1)),
        )
        .await;
        drop(worker);
        assert!(
            matches!(&result, Ok(Err(error)) if error == "desktop control flush timed out"),
            "bounded admission result: {result:?}"
        );
        assert!(session.task.is_none());
    }

    #[tokio::test]
    async fn provider_packet_queue_preserves_boundaries_and_reports_loss() {
        let (io, mut outgoing, _incoming, _failure) = provider_io(1);
        assert!(io.try_send(&[1, 2, 3]).unwrap());
        assert!(!io.try_send(&[4, 5]).unwrap());
        assert_eq!(outgoing.recv().await, Some(vec![1, 2, 3]));
        assert!(io.try_send(&[6]).unwrap());
        assert_eq!(outgoing.recv().await, Some(vec![6]));
        assert!(io.try_send(&[]).is_err());
        assert!(
            io.try_send(&vec![0; MAX_PROVIDER_DATAGRAM_BYTES + 1])
                .is_err()
        );
        drop(outgoing);
        assert!(io.try_send(&[7]).is_err());
    }

    #[tokio::test]
    async fn provider_failure_ends_negotiation_before_an_answer_and_joins() {
        let (io, _outgoing, _incoming, failure) = provider_io(32);
        let (mut host, _) = start_host_with_provider(binding(), config(vec![]), io)
            .await
            .unwrap();
        let mut state = host.state();
        failure.send_replace(Some("owned session ended".into()));
        let observed = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if matches!(&*state.borrow(), TransportState::Failed(error) if error.contains("owned session ended")) {
                    return Ok::<(), String>(());
                }
                state.changed().await.map_err(|_| "state closed before failure")?;
            }
        }).await;
        let joined = stop_and_join(&mut host).await;
        assert!(
            matches!(&observed, Ok(Ok(()))),
            "provider failure observation: {observed:?}"
        );
        assert!(
            matches!(&joined, Err(error) if error.contains("owned session ended") && !error.contains("graceful stop timed out")),
            "provider worker cleanup: {joined:?}"
        );
        assert!(host.task.is_none(), "failed worker did not join");
    }

    #[tokio::test]
    async fn requested_stop_precedes_provider_channel_closure() {
        let (io, outgoing, incoming, failure) = provider_io(32);
        let (mut worker, host) = prepare(binding(), config(vec![]), true).await.unwrap();
        worker.attach_provider(io);
        // Poll the owned worker into its suspended select before making both
        // stop and provider closure ready. No spawned job can outlive this test.
        let mut run = Box::pin(worker.run());
        let initial = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(run.as_mut(), cx))
        })
        .await;
        let pending = initial.is_pending();
        host.stop.send_replace(true);
        drop(outgoing);
        drop(incoming);
        drop(failure);
        let result = match initial {
            std::task::Poll::Pending => {
                tokio::time::timeout(Duration::from_secs(2), run.as_mut()).await
            }
            std::task::Poll::Ready(result) => Ok(result),
        };
        drop(run);
        assert!(
            pending,
            "worker did not reach the suspended receive select: {result:?}"
        );
        assert!(
            matches!(&result, Ok(Ok(()))),
            "requested provider stop: {result:?}"
        );
        assert!(matches!(&*host.state.borrow(), TransportState::Closed));
        assert!(host.task.is_none());
    }

    #[tokio::test]
    async fn forced_stop_joins_owned_worker_and_remains_a_failure() {
        let (io, _outgoing, _incoming, _failure) = provider_io(32);
        let (mut host, _) = start_host_with_provider(binding(), config(vec![]), io)
            .await
            .unwrap();
        let result = host.abort_and_join().await;
        assert!(
            matches!(&result, Err(error) if error.starts_with("forced desktop media stop:")),
            "forced stop outcome: {result:?}"
        );
        assert!(host.task.is_none(), "forced stop did not join its worker");
    }

    #[tokio::test]
    async fn provider_start_rejects_multiple_peer_identities() {
        let (io, _outgoing, _incoming, _failure) = provider_io(32);
        let routes = vec![
            "127.0.0.1:40001".parse().unwrap(),
            "127.0.0.1:40002".parse().unwrap(),
        ];
        assert!(
            start_host_with_provider(binding(), config(routes), io)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn terminal_confirmation_is_acknowledged_before_host_close() {
        let host_binding = binding();
        let viewer_binding = BoundSession {
            local_account: host_binding.remote_account.clone(),
            remote_account: host_binding.local_account.clone(),
            ..host_binding.clone()
        };
        let (mut host, offer) = start_host(host_binding.clone(), config(vec![]))
            .await
            .unwrap();
        let started = start_viewer(
            viewer_binding.clone(),
            config(vec![offer.local_candidate]),
            &offer.sdp,
        )
        .await;
        let (mut viewer, answer) = match started {
            Ok(started) => started,
            Err(error) => {
                let cleanup = stop_and_join(&mut host).await;
                panic!("terminal viewer setup: {error}; host cleanup: {cleanup:?}");
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(12), async {
            host.apply_answer(&host_binding, &answer.sdp, vec![answer.local_candidate])
                .await?;
            let mut host_feedback = host.encoder_feedback();
            let mut viewer_feedback = viewer.encoder_feedback();
            while !host_feedback.borrow().control_ready {
                host_feedback
                    .changed()
                    .await
                    .map_err(|_| "host feedback closed")?;
            }
            while !viewer_feedback.borrow().control_ready {
                viewer_feedback
                    .changed()
                    .await
                    .map_err(|_| "viewer feedback closed")?;
            }
            host.stop_sending_media(&host_binding)?;
            host.send_control(&host_binding, vec![20])?;
            if viewer.next_retained_control().await != Some(vec![20]) {
                return Err("terminal report changed".to_owned());
            }
            viewer.send_control(&viewer_binding, vec![21])?;
            if host.next_retained_control().await != Some(vec![21]) {
                return Err("terminal receipt acknowledgement changed".to_owned());
            }
            host.send_control(&host_binding, vec![22])?;
            let mut viewer_state = viewer.state();
            let (host_close, peer_close) = tokio::join!(
                async {
                    host.flush_control(&host_binding, Duration::from_secs(2))
                        .await?;
                    host.stop().await
                },
                async {
                    if viewer.next_retained_control().await != Some(vec![22]) {
                        return Err("terminal confirmation changed".to_owned());
                    }
                    // Do not stop the receiver here: its RTC must emit the
                    // actual delayed SACK while the host waits for flush.
                    loop {
                        match &*viewer_state.borrow() {
                            TransportState::Failed(error)
                                if error == "desktop media connection closed" =>
                            {
                                return Ok(());
                            }
                            TransportState::Failed(error) => return Err(error.clone()),
                            TransportState::Closed => {
                                return Err("viewer ended before remote RTC closure".to_owned());
                            }
                            _ => {}
                        }
                        viewer_state
                            .changed()
                            .await
                            .map_err(|_| "viewer state closed without peer closure")?;
                    }
                },
            );
            host_close?;
            peer_close?;
            Ok::<(), String>(())
        })
        .await;
        let (host_cleanup, viewer_cleanup) =
            tokio::join!(stop_and_join(&mut host), stop_and_join(&mut viewer));
        assert!(
            matches!(&result, Ok(Ok(()))),
            "terminal close flow: {result:?}"
        );
        assert!(host_cleanup.is_ok(), "host cleanup: {host_cleanup:?}");
        // Preserve str0m's ambiguous remote-closure diagnostic rather than
        // claiming it identifies a clean peer shutdown.
        assert!(
            matches!(&viewer_cleanup, Err(error) if error == "desktop media connection closed"),
            "viewer closure diagnostic: {viewer_cleanup:?}"
        );
        assert!(host.task.is_none() && viewer.task.is_none());
    }

    #[tokio::test]
    async fn owned_provider_pair_preserves_media_control_and_queue_residence() {
        let host_binding = binding();
        let viewer_binding = BoundSession {
            local_account: host_binding.remote_account.clone(),
            remote_account: host_binding.local_account.clone(),
            ..host_binding.clone()
        };
        let (host_to_viewer, viewer_inbound) = mpsc::channel(32);
        let (viewer_to_host, host_inbound) = mpsc::channel(32);
        let (_host_failure_tx, host_failure) = watch::channel(None);
        let (_viewer_failure_tx, viewer_failure) = watch::channel(None);
        let host_io = ProviderDatagramIo {
            outbound: host_to_viewer,
            inbound: host_inbound,
            failure: host_failure,
            peer_stop_intent: PeerStopIntent::default(),
        };
        let viewer_io = ProviderDatagramIo {
            outbound: viewer_to_host,
            inbound: viewer_inbound,
            failure: viewer_failure,
            peer_stop_intent: PeerStopIntent::default(),
        };
        let (mut host, offer) =
            start_host_with_provider(host_binding.clone(), config(vec![]), host_io)
                .await
                .unwrap();
        let started = start_viewer_with_provider(
            viewer_binding.clone(),
            config(vec![offer.local_candidate]),
            &offer.sdp,
            viewer_io,
        )
        .await;
        let (mut viewer, answer) = match started {
            Ok(started) => started,
            Err(error) => {
                let cleanup = stop_and_join(&mut host).await;
                panic!("provider viewer start failed: {error}; host cleanup: {cleanup:?}");
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(12), async {
            host.apply_answer(&host_binding, &answer.sdp, vec![answer.local_candidate])
                .await?;
            let mut host_feedback = host.encoder_feedback();
            let mut viewer_feedback = viewer.encoder_feedback();
            while !host_feedback.borrow().control_ready {
                host_feedback
                    .changed()
                    .await
                    .map_err(|_| "host feedback closed")?;
            }
            while !viewer_feedback.borrow().control_ready {
                viewer_feedback
                    .changed()
                    .await
                    .map_err(|_| "viewer feedback closed")?;
            }
            if host_feedback.borrow().route_mode != TransportRouteMode::ProviderOrderedDatagram
                || viewer_feedback.borrow().route_mode
                    != TransportRouteMode::ProviderOrderedDatagram
            {
                return Err("provider route was mislabeled".to_owned());
            }
            for payload in [vec![1, 2], vec![3], vec![4, 5, 6]] {
                viewer.send_control(&viewer_binding, payload.clone())?;
                if host.next_control().await != Some(payload) {
                    return Err("provider control payload changed".to_owned());
                }
            }
            // These encoded-frame fixtures model two encodings of one static
            // capture; this checks transport timestamps, not an encoder or a
            // latency target. Capture age exceeds the whole bounded observation.
            let payload: Arc<[u8]> = vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21].into();
            let captured_at = Instant::now()
                .checked_sub(Duration::from_secs(60))
                .ok_or("local clock cannot represent the old capture fixture")?;
            let mut previous_received_pts = None;
            for (index, pts90k) in [9_000, 12_000].into_iter().enumerate() {
                let encoded_at = Instant::now();
                let submitted_at = Instant::now();
                let submitted = host.submit_h264(
                    &host_binding,
                    EncodedFrame {
                        binding: host_binding.clone(),
                        bytes: payload.clone(),
                        pts90k,
                        keyframe: true,
                        captured_at,
                        encoded_at,
                    },
                )?;
                if submitted != SubmitResult::Queued {
                    return Err(format!(
                        "static-frame fixture was not queued: {submitted:?}"
                    ));
                }
                let received = viewer
                    .next_frame()
                    .await?
                    .ok_or("provider viewer ended before media")?;
                let received_by = Instant::now();
                if received.bytes.as_ref() != payload.as_ref()
                    || !received.keyframe
                    || (index == 0 && !received.reset_decoder)
                {
                    return Err("provider media bytes or recovery flags changed".to_owned());
                }
                if previous_received_pts.is_some_and(|previous| received.pts90k <= previous) {
                    return Err("static-frame media clock did not advance".to_owned());
                }
                previous_received_pts = Some(received.pts90k);
                if received.received_at < submitted_at || received.received_at > received_by {
                    return Err("local media receipt clock was replaced".to_owned());
                }
                let feedback = host_feedback.borrow();
                if feedback.sent_frames != index as u64 + 1 {
                    return Err("queue metric does not belong to the current frame".to_owned());
                }
                let queue_age = feedback
                    .last_send_queue_age
                    .ok_or("sent frame lacks queue residence metric")?;
                let observation = received_by
                    .checked_duration_since(submitted_at)
                    .ok_or("local observation clock moved backwards")?;
                if queue_age > observation {
                    return Err("queue residence includes time before submission".to_owned());
                }
            }
            host.stop_sending_media(&host_binding)?;
            host.stop_sending_media(&host_binding)?;
            let now = Instant::now();
            if host.submit_h264(
                &host_binding,
                EncodedFrame {
                    binding: host_binding.clone(),
                    bytes: payload,
                    pts90k: 15_000,
                    keyframe: true,
                    captured_at: now,
                    encoded_at: now,
                },
            )? != SubmitResult::Closed
            {
                return Err("host frame admission remained open after media stop".to_owned());
            }
            let terminal = vec![8, 9, 10];
            host.send_control(&host_binding, terminal.clone())?;
            host.flush_control(&host_binding, Duration::from_secs(2))
                .await?;
            if viewer.next_retained_control().await != Some(terminal) {
                return Err("terminal control was not retained after media stop".to_owned());
            }
            let ack = vec![11, 12];
            viewer.send_control(&viewer_binding, ack.clone())?;
            viewer
                .flush_control(&viewer_binding, Duration::from_secs(2))
                .await?;
            if host.next_retained_control().await != Some(ack) {
                return Err("terminal control acknowledgement changed".to_owned());
            }
            Ok::<(), String>(())
        })
        .await;
        // Establish both stop intents before either worker can drop its channels.
        host.stop.send_replace(true);
        viewer.stop.send_replace(true);
        let (host_stop, viewer_stop) =
            tokio::join!(stop_and_join(&mut host), stop_and_join(&mut viewer),);
        assert!(
            matches!(&result, Ok(Ok(()))),
            "owned provider transport result: {result:?}"
        );
        assert!(host_stop.is_ok(), "host cleanup: {host_stop:?}");
        assert!(viewer_stop.is_ok(), "viewer cleanup: {viewer_stop:?}");
        assert!(host.task.is_none() && viewer.task.is_none());
    }
}

#[cfg(test)]
mod diagnostic_tests {
    use super::*;

    #[test]
    fn cached_queue_age_and_staleness_remain_distinct() {
        let now = Instant::now();
        let mut diagnostics = TransportDiagnostics::default();
        assert!(diagnostics.metrics(now).is_none());
        diagnostics.observe_queue(now, 1024, 2, Some(now - Duration::from_millis(7)));
        diagnostics.observe_queue(now, 1024, 2, Some(now - Duration::from_millis(7)));
        let sample = diagnostics
            .metrics(now + Duration::from_millis(40))
            .unwrap()
            .stream_send_queue
            .unwrap();
        assert_eq!(sample.distinct_samples, 1);
        assert_eq!(sample.age_at_sample_us, Some(7000));
        assert_eq!(sample.sample_staleness_us, Some(40000));
        // Identical values at a distinct library timestamp are still a new sample.
        let next = now + Duration::from_millis(50);
        diagnostics.observe_queue(next, 1024, 2, Some(next - Duration::from_millis(7)));
        diagnostics.observe_queue(next + Duration::from_millis(10), 0, 0, None);
        let sample = diagnostics
            .metrics(next + Duration::from_millis(10))
            .unwrap()
            .stream_send_queue
            .unwrap();
        assert_eq!(sample.distinct_samples, 3);
        assert_eq!((sample.bytes, sample.packets), (0, 0));
        assert_eq!(sample.age_at_sample_us, None);
        assert_eq!(sample.max_bytes, 1024);
        assert_eq!(sample.max_age_at_sample_us, Some(7000));
        assert!(!sample.invalid_timestamps);
    }

    #[test]
    fn invalid_queue_timestamps_are_not_zero_latency() {
        let now = Instant::now();
        let mut diagnostics = TransportDiagnostics::default();
        diagnostics.observe_queue(now, 1, 1, Some(now + Duration::from_millis(1)));
        let sample = diagnostics
            .metrics(now - Duration::from_millis(1))
            .unwrap()
            .stream_send_queue
            .unwrap();
        assert_eq!(sample.age_at_sample_us, None);
        assert_eq!(sample.sample_staleness_us, None);
        assert!(sample.invalid_timestamps);
        assert_eq!(sample.max_age_at_sample_us, None);
    }

    #[test]
    fn diagnostic_updates_do_not_notify_feedback_observers() {
        let now = Instant::now();
        let (tx, rx) = watch::channel(EncoderFeedback::default());
        assert!(!tx.send_if_modified(|feedback| {
            feedback.diagnostics.observe_queue(now, 8, 1, Some(now));
            false
        }));
        assert!(!rx.has_changed().unwrap());
        assert_eq!(rx.borrow().keyframe_requests, 0);
        assert_eq!(rx.borrow().bitrate_bps, None);
        assert!(!rx.borrow().control_ready);
        assert_eq!(
            rx.borrow()
                .diagnostics
                .metrics(now)
                .unwrap()
                .stream_send_queue
                .unwrap()
                .bytes,
            8
        );
    }

    #[test]
    fn egress_preserves_missing_reports_and_separate_event_age() {
        let now = Instant::now();
        let mut diagnostics = TransportDiagnostics::default();
        let mut stats = str0m::stats::MediaEgressStats {
            mid: "video".into(),
            rid: None,
            bytes: 1000,
            packets: 3,
            firs: 0,
            plis: 1,
            nacks: 2,
            rtt: Some(Duration::from_millis(4)),
            loss: Some(0.25),
            timestamp: now,
            remote: None,
        };
        diagnostics.observe_egress(&stats);
        let first = diagnostics
            .metrics(now + Duration::from_millis(600))
            .unwrap()
            .media_egress
            .unwrap();
        assert_eq!(first.rtcp_rtt_us, Some(4000));
        assert_eq!(first.event_staleness_us, Some(600_000));
        stats.timestamp += Duration::from_secs(1);
        stats.bytes += 50;
        stats.rtt = None;
        stats.loss = None;
        diagnostics.observe_egress(&stats);
        let second = diagnostics
            .metrics(stats.timestamp)
            .unwrap()
            .media_egress
            .unwrap();
        assert_eq!(second.events, 2);
        assert_eq!(second.bytes, 1050);
        assert_eq!(second.rtcp_rtt_us, None);
        assert_eq!(second.rtcp_loss_fraction, None);
        stats.loss = Some(f32::NAN);
        diagnostics.observe_egress(&stats);
        let invalid = diagnostics.metrics(now).unwrap().media_egress.unwrap();
        assert_eq!(invalid.rtcp_loss_fraction, None);
        assert_eq!(invalid.event_staleness_us, None);
        assert!(invalid.invalid_timestamp);
    }
}
