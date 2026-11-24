#![forbid(unsafe_code)]

//! Owned bridge through an accepted Centeral Datagram application session.
//! This fallback uses the Provider's shared ordered connection. Packet counters
//! and local IPC timings never establish remote display latency.
//! The controller retains its sole event dispatcher and signaling outbox until
//! the separate stop acknowledgement handshake ends.

use crate::sdk_datagram::{DatagramProvider, RouteBinding};
use crate::transport::{MAX_PROVIDER_DATAGRAM_BYTES, PeerStopIntent, ProviderDatagramIo};
use crate::types::ProviderContext;
use centeral_sdk::protocol::{Event, SessionStatus};
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

const PACKET_QUEUE: usize = 32;
const SEND_BOUND: Duration = Duration::from_secs(4);
const LOCAL_JOIN_BOUND: Duration = Duration::from_secs(10);
const PEER_ACK_BOUND: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteStats {
    pub submitted_packets: u64,
    pub received_packets: u64,
    pub dropped_inbound_packets: u64,
    pub completed_sends: u64,
    /// A failed IPC request might have delivered its packet.
    pub uncertain_sends: u64,
    /// Local request-to-Provider acknowledgement, never remote render latency.
    pub last_provider_send_us: u64,
}

#[derive(Default)]
struct Counters {
    submitted: AtomicU64,
    received: AtomicU64,
    dropped: AtomicU64,
    completed: AtomicU64,
    uncertain: AtomicU64,
    last_send_us: AtomicU64,
}

impl Counters {
    fn snapshot(&self) -> RouteStats {
        RouteStats {
            submitted_packets: self.submitted.load(Ordering::Relaxed),
            received_packets: self.received.load(Ordering::Relaxed),
            dropped_inbound_packets: self.dropped.load(Ordering::Relaxed),
            completed_sends: self.completed.load(Ordering::Relaxed),
            uncertain_sends: self.uncertain.load(Ordering::Relaxed),
            last_provider_send_us: self.last_send_us.load(Ordering::Relaxed),
        }
    }
}

/// Carried inside the existing authenticated, instance-addressed envelope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteStopRequest {
    pub stream_id: String,
    pub generation: u64,
    pub provider_session_id: String,
    pub nonce: String,
}

/// A peer report, not independently observed remote process state.
/// Joined must cover that peer's media, input and Provider route workers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteStopAck {
    pub request: RouteStopRequest,
    pub joined: bool,
    pub input_released: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteCloseReport {
    pub local_joined: bool,
    pub provider_close_acknowledged: bool,
    pub peer_stop_acknowledged: bool,
    pub peer_joined: bool,
    pub peer_input_released: bool,
    pub cleanup_pending: bool,
    pub errors: Vec<String>,
    pub stats: RouteStats,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IngressResult {
    Unrelated,
    StaleContext,
    Accepted,
    Dropped,
    Closed,
    /// A fully bound Closed record after validated peer media terminal intent.
    ExpectedPeerClose,
}

struct Shared {
    binding: RouteBinding,
    accepting: AtomicBool,
    expected_receiver_close: AtomicBool,
    peer_stop_intent: PeerStopIntent,
    counters: Counters,
    failure: watch::Sender<Option<String>>,
    stop: watch::Sender<bool>,
    expected_stop: Mutex<Option<RouteStopRequest>>,
    peer_ack: watch::Sender<Option<RouteStopAck>>,
}

impl Shared {
    fn fail(&self, error: &str) {
        self.failure.send_if_modified(|current| {
            if current.is_none() {
                *current = Some(error.to_owned());
                true
            } else {
                false
            }
        });
        self.accepting.store(false, Ordering::Release);
        self.stop.send_replace(true);
    }

    fn request_matches(&self, request: &RouteStopRequest) -> bool {
        request.stream_id == self.binding.stream.session_id
            && request.generation == self.binding.stream.generation
            && request.provider_session_id == self.binding.provider_session_id
            && request.nonce.len() == 64
            && request.nonce.bytes().all(|byte| byte.is_ascii_hexdigit())
    }

    fn peer_matches(&self, account: &str, device: &str, instance: &str) -> bool {
        account == self.binding.stream.remote_account
            && device == self.binding.remote_device
            && instance == self.binding.remote_instance
    }
}

/// Used by the controller's existing event dispatcher; no second WaitEvents loop.
#[derive(Clone)]
pub struct RouteIngress {
    shared: Arc<Shared>,
    packets: mpsc::Sender<Vec<u8>>,
}

impl RouteIngress {
    pub fn event(&self, context: &ProviderContext, event: &Event) -> IngressResult {
        if !self.shared.binding.matches_context(context) {
            return IngressResult::StaleContext;
        }
        match event {
            Event::SessionDatagram {
                session_id,
                payload,
            } if session_id == &self.shared.binding.provider_session_id => {
                if !self.shared.accepting.load(Ordering::Acquire) {
                    return IngressResult::Closed;
                }
                if payload.is_empty() || payload.len() > MAX_PROVIDER_DATAGRAM_BYTES {
                    self.shared
                        .fail("Provider media datagram exceeded its packet bound");
                    return IngressResult::Closed;
                }
                match self.packets.try_send(payload.clone()) {
                    Ok(()) => {
                        self.shared
                            .counters
                            .received
                            .fetch_add(1, Ordering::Relaxed);
                        IngressResult::Accepted
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        // Packet loss retains WebRTC recovery semantics. This
                        // does not discard arbitrary compressed video frames.
                        self.shared.counters.dropped.fetch_add(1, Ordering::Relaxed);
                        IngressResult::Dropped
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        if self.shared.expected_receiver_close.load(Ordering::Acquire) {
                            self.shared.accepting.store(false, Ordering::Release);
                            return IngressResult::Closed;
                        }
                        self.shared.fail("Provider media receiver closed");
                        IngressResult::Closed
                    }
                }
            }
            Event::SessionChanged(record)
                if record.id == self.shared.binding.provider_session_id =>
            {
                if self.shared.peer_stop_intent.is_marked()
                    && self.shared.binding.validate_closed(record).is_ok()
                {
                    // Do not stop packet admission or clear an earlier failure:
                    // the final RTC confirmation may still need to drain.
                    return IngressResult::ExpectedPeerClose;
                }
                if !self.shared.accepting.load(Ordering::Acquire) {
                    return IngressResult::Closed;
                }
                if record.status != SessionStatus::Open {
                    self.shared.fail("Provider media session closed");
                    return IngressResult::Closed;
                }
                if self.shared.binding.validate_open(record).is_err() {
                    self.shared.fail("Provider media session binding changed");
                    return IngressResult::Closed;
                }
                IngressResult::Accepted
            }
            _ => IngressResult::Unrelated,
        }
    }

    /// Caller first validates authenticated Message.from and the current
    /// instance-addressed challenge binding. SessionRequested alone is not proof.
    pub fn peer_stopped(
        &self,
        context: &ProviderContext,
        account: &str,
        device: &str,
        instance: &str,
        ack: RouteStopAck,
    ) -> Result<(), String> {
        if !self.shared.binding.matches_context(context)
            || !self.shared.peer_matches(account, device, instance)
            || !self.shared.request_matches(&ack.request)
        {
            return Err("Provider media stop acknowledgement is stale".into());
        }
        let expected = self
            .shared
            .expected_stop
            .lock()
            .map_err(|_| "Provider media stop state is unavailable")?;
        if expected.as_ref() != Some(&ack.request) {
            return Err("Provider media stop acknowledgement was not requested".into());
        }
        if let Some(previous) = self.shared.peer_ack.borrow().as_ref() {
            return if previous == &ack {
                Ok(())
            } else {
                Err("Provider media stop acknowledgement changed".into())
            };
        }
        self.shared.peer_ack.send_replace(Some(ack));
        Ok(())
    }
}

pub struct OwnedProviderRoute {
    shared: Arc<Shared>,
    provider: Arc<dyn DatagramProvider>,
    send_job: Option<JoinHandle<Result<(), String>>>,
    close_job: Option<JoinHandle<Result<(), String>>>,
    close_attempted: bool,
    report: RouteCloseReport,
}

impl OwnedProviderRoute {
    /// Provider is created for this exact validated Open binding. Its owner must
    /// retain this route and await shutdown_local instead of detaching jobs.
    pub fn start(
        binding: RouteBinding,
        provider: Arc<dyn DatagramProvider>,
    ) -> Result<(Self, RouteIngress, ProviderDatagramIo), String> {
        binding.validate()?;
        if !binding.matches_binding(provider.binding()) {
            return Err("Provider media adapter belongs to a different session".into());
        }
        let (outbound, outgoing) = mpsc::channel(PACKET_QUEUE);
        let (packets, inbound) = mpsc::channel(PACKET_QUEUE);
        let (failure, failure_rx) = watch::channel(None);
        let (stop, stop_rx) = watch::channel(false);
        let (peer_ack, _) = watch::channel(None);
        let peer_stop_intent = PeerStopIntent::default();
        let shared = Arc::new(Shared {
            binding,
            accepting: AtomicBool::new(true),
            expected_receiver_close: AtomicBool::new(false),
            peer_stop_intent: peer_stop_intent.clone(),
            counters: Counters::default(),
            failure,
            stop,
            expected_stop: Mutex::new(None),
            peer_ack,
        });
        let send_job = tokio::spawn(send_packets(
            provider.clone(),
            outgoing,
            stop_rx,
            shared.clone(),
        ));
        Ok((
            Self {
                shared: shared.clone(),
                provider,
                send_job: Some(send_job),
                close_job: None,
                close_attempted: false,
                report: RouteCloseReport::default(),
            },
            RouteIngress { shared, packets },
            ProviderDatagramIo {
                outbound,
                inbound,
                failure: failure_rx,
                peer_stop_intent,
            },
        ))
    }

    pub fn binding(&self) -> &RouteBinding {
        &self.shared.binding
    }

    pub fn stats(&self) -> RouteStats {
        self.shared.counters.snapshot()
    }

    /// Mark intentional media shutdown before invoking its release-and-stop
    /// operation. Packets continue flowing while RTC is alive, including the
    /// input release acknowledgement. Only its eventual receiver closure is
    /// expected; this marker does not stop or join either route worker.
    pub fn prepare_media_stop(&self) {
        self.shared
            .expected_receiver_close
            .store(true, Ordering::Release);
    }

    /// Caller dispatches the returned request through its owned signaling outbox.
    /// Repeated calls return the same nonce, allowing exact dispatch reconciliation.
    pub fn stop_request(&self) -> Result<RouteStopRequest, String> {
        let mut expected = self
            .shared
            .expected_stop
            .lock()
            .map_err(|_| "Provider media stop state is unavailable")?;
        if let Some(request) = expected.as_ref() {
            return Ok(request.clone());
        }
        let random = rand::random::<[u8; 32]>();
        let mut nonce = String::with_capacity(64);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for byte in random {
            nonce.push(char::from(HEX[usize::from(byte >> 4)]));
            nonce.push(char::from(HEX[usize::from(byte & 15)]));
        }
        let request = RouteStopRequest {
            stream_id: self.shared.binding.stream.session_id.clone(),
            generation: self.shared.binding.stream.generation,
            provider_session_id: self.shared.binding.provider_session_id.clone(),
            nonce,
        };
        *expected = Some(request.clone());
        Ok(request)
    }

    /// Join local jobs FIRST. No peer wait occurs here: simultaneous Stop must
    /// still let both peers publish their own local completion.
    /// Call after media shutdown attempts its data-channel release acknowledgement.
    /// Cancellation retains each JoinHandle for a later call to join.
    pub async fn shutdown_local(&mut self) -> RouteCloseReport {
        self.shared.accepting.store(false, Ordering::Release);
        self.shared.stop.send_replace(true);
        let deadline = tokio::time::Instant::now() + LOCAL_JOIN_BOUND;
        if let Some(job) = self.send_job.as_mut() {
            match tokio::time::timeout_at(deadline, job).await {
                Ok(result) => {
                    self.send_job.take();
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => self.record_error(error),
                        Err(_) => self
                            .record_error("Provider media sender did not complete normally".into()),
                    }
                }
                Err(_) => {
                    self.record_error("Provider media sender join timed out".into());
                    return self.snapshot();
                }
            }
        }
        if !self.close_attempted {
            self.close_attempted = true;
            let provider = self.provider.clone();
            self.close_job = Some(tokio::spawn(async move {
                match tokio::time::timeout(SEND_BOUND, provider.close()).await {
                    Ok(result) => result,
                    Err(_) => Err(
                        "Provider media session close timed out; remote state is unknown".into(),
                    ),
                }
            }));
        }
        if let Some(job) = self.close_job.as_mut() {
            match tokio::time::timeout_at(deadline, job).await {
                Ok(result) => {
                    self.close_job.take();
                    match result {
                        Ok(Ok(())) => self.report.provider_close_acknowledged = true,
                        Ok(Err(error)) => self.record_error(error),
                        Err(_) => self.record_error(
                            "Provider media close worker did not complete normally".into(),
                        ),
                    }
                }
                Err(_) => self.record_error("Provider media close worker join timed out".into()),
            }
        }
        self.snapshot()
    }

    /// Peer reply does not wait on our own peer acknowledgement. A false input
    /// release result must be transmitted, never silently converted to success.
    #[allow(clippy::too_many_arguments)]
    pub fn stopped_reply(
        &self,
        context: &ProviderContext,
        account: &str,
        device: &str,
        instance: &str,
        request: RouteStopRequest,
        local_media_joined: bool,
        input_released: bool,
    ) -> Result<RouteStopAck, String> {
        if !self.shared.binding.matches_context(context)
            || !self.shared.peer_matches(account, device, instance)
            || !self.shared.request_matches(&request)
        {
            return Err("Provider media stop request is stale".into());
        }
        Ok(RouteStopAck {
            request,
            joined: local_media_joined
                && self.send_job.is_none()
                && self.close_attempted
                && self.close_job.is_none(),
            input_released,
        })
    }

    /// Call after shutdown_local and dispatch of any reply owed to the peer.
    pub async fn wait_peer_stop(&mut self) -> RouteCloseReport {
        if self
            .shared
            .expected_stop
            .lock()
            .map_or(true, |value| value.is_none())
        {
            self.record_error("Provider media stop request was not prepared".into());
            return self.snapshot();
        }
        let mut replies = self.shared.peer_ack.subscribe();
        let wait = async {
            loop {
                if let Some(ack) = replies.borrow().clone() {
                    return Some(ack);
                }
                if replies.changed().await.is_err() {
                    return None;
                }
            }
        };
        match tokio::time::timeout(PEER_ACK_BOUND, wait).await {
            Ok(Some(ack)) => {
                self.report.peer_stop_acknowledged = true;
                self.report.peer_joined = ack.joined;
                self.report.peer_input_released = ack.input_released;
                if !ack.joined {
                    self.record_error("Peer reported unfinished desktop workers".into());
                }
                if !ack.input_released {
                    self.record_error("Peer did not confirm desktop input release".into());
                }
            }
            Ok(None) | Err(_) => {
                self.record_error("Peer desktop stop acknowledgement is unavailable".into());
            }
        }
        self.snapshot()
    }

    pub fn snapshot(&self) -> RouteCloseReport {
        let mut report = self.report.clone();
        if let Some(error) = self.shared.failure.borrow().as_ref()
            && !report.errors.contains(error)
        {
            report.errors.push(error.clone());
        }
        report.local_joined =
            self.send_job.is_none() && self.close_attempted && self.close_job.is_none();
        report.cleanup_pending = !report.local_joined
            || !report.provider_close_acknowledged
            || !report.peer_stop_acknowledged
            || !report.peer_joined
            || !report.peer_input_released;
        report.stats = self.stats();
        report
    }

    fn record_error(&mut self, error: String) {
        if self.report.errors.len() < 16 && !self.report.errors.contains(&error) {
            self.report.errors.push(error);
        }
    }
}

impl Drop for OwnedProviderRoute {
    fn drop(&mut self) {
        // Defensive admission stop only: it is NOT joined-cleanup evidence.
        if self.send_job.is_some() || self.close_job.is_some() {
            self.shared
                .fail("Provider media owner dropped before workers joined");
        }
        self.shared.accepting.store(false, Ordering::Release);
        self.shared.stop.send_replace(true);
    }
}

async fn send_packets(
    provider: Arc<dyn DatagramProvider>,
    mut packets: mpsc::Receiver<Vec<u8>>,
    mut stop: watch::Receiver<bool>,
    shared: Arc<Shared>,
) -> Result<(), String> {
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        let packet = tokio::select! {
            biased;
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() { return Ok(()); }
                continue;
            }
            packet = packets.recv() => match packet {
                Some(packet) => packet,
                None => return Ok(()),
            },
        };
        if packet.is_empty() || packet.len() > MAX_PROVIDER_DATAGRAM_BYTES {
            shared.fail("Provider media output exceeded its packet bound");
            return Err("Provider media output exceeded its packet bound".into());
        }
        shared.counters.submitted.fetch_add(1, Ordering::Relaxed);
        let observed = std::time::Instant::now();
        // Complete this bounded request even after Stop, preserving its result.
        let result = tokio::time::timeout(SEND_BOUND, provider.send_datagram(packet)).await;
        shared.counters.last_send_us.store(
            observed.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,
            Ordering::Relaxed,
        );
        match result {
            Ok(Ok(())) => {
                shared.counters.completed.fetch_add(1, Ordering::Relaxed);
            }
            Ok(Err(error)) => {
                shared.counters.uncertain.fetch_add(1, Ordering::Relaxed);
                shared.fail("Provider media datagram send failed");
                return Err(error);
            }
            Err(_) => {
                shared.counters.uncertain.fetch_add(1, Ordering::Relaxed);
                shared.fail("Provider media datagram send timed out");
                return Err("Provider media datagram send timed out; delivery is unknown".into());
            }
        }
    }
}

#[cfg(test)]
#[path = "provider_route_tests.rs"]
mod tests;
