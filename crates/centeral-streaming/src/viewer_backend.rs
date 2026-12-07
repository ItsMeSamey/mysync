#![forbid(unsafe_code)]

use crate::backend::{
    BoxFuture, Capabilities, Description, InputAdmission, InputReleaseReport, LiveMedia,
    MediaBackend, MediaEvent, ShutdownReport, StartContext, StartFailure, StartedHost,
    StartedViewer, VideoFormat,
};
use crate::control_reply::{ControlAck, ControlReply, decode_reply, encode_ack};
use crate::input::{InputEvent, InputPacket, InputQueue, MAX_INPUT_BYTES};
use crate::transport::{self, EncoderFeedback, TransportConfig, TransportSession, TransportState};
use crate::types::StreamBinding;
use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::sync::watch;

const RELEASE_ACK_WAIT: Duration = Duration::from_secs(5);
const HOST_STOP_CONFIRM_WAIT: Duration = Duration::from_secs(5);

/// Android and desktop share this transport/input owner; decoding stays in the UI.
#[derive(Clone, Debug, Default)]
pub struct ViewerBackend;

impl ViewerBackend {
    pub fn new() -> Self {
        Self
    }
}

impl MediaBackend for ViewerBackend {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            can_host: false,
            can_control: false,
            uses_system_picker: false,
            unavailable_reason: Some("Desktop capture is unavailable on this device".into()),
        }
    }

    fn start_host(
        &self,
        _context: StartContext,
    ) -> BoxFuture<'static, Result<StartedHost, StartFailure>> {
        Box::pin(async {
            Err("Desktop capture is unavailable on this device"
                .to_owned()
                .into())
        })
    }

    fn start_viewer(
        &self,
        context: StartContext,
        offer: Description,
        format: VideoFormat,
        control_permitted: bool,
    ) -> BoxFuture<'static, Result<StartedViewer, StartFailure>> {
        Box::pin(async move {
            if context.provider.account_id != context.binding.local_account
                || context.provider.generation == 0
            {
                return Err("Desktop viewing belongs to a different provider lifetime"
                    .to_owned()
                    .into());
            }
            format.validate().map_err(StartFailure::from)?;
            let profile = h264_profile_level_id(&format.sps_annex_b).map_err(StartFailure::from)?;
            if *context.stop.borrow() {
                return Err("Desktop viewing was cancelled".to_owned().into());
            }
            let (transport, signal) = if let Some(io) = context.provider_route {
                let config = provider_route_config(&offer.candidates, profile)
                    .map_err(StartFailure::from)?;
                transport::start_viewer_with_provider(
                    context.binding.clone(),
                    config,
                    &offer.sdp,
                    io,
                )
                .await
                .map_err(StartFailure::from)?
            } else {
                let (bind_addr, routes) = local_route(&offer.candidates)
                    .await
                    .map_err(StartFailure::from)?;
                if *context.stop.borrow() {
                    return Err("Desktop viewing was cancelled".to_owned().into());
                }
                let config = TransportConfig {
                    bind_addr,
                    peer_routes: routes,
                    h264_profile_level_id: profile,
                    initial_bitrate_bps: 4_000_000,
                };
                transport::start_viewer(context.binding.clone(), config, &offer.sdp)
                    .await
                    .map_err(StartFailure::from)?
            };
            let answer = Description {
                sdp: signal.sdp,
                candidates: vec![signal.local_candidate],
            };
            let state = transport.state();
            let feedback = transport.encoder_feedback();
            let media = ViewerMedia {
                binding: context.binding,
                transport,
                state,
                feedback,
                input: InputQueue::default(),
                pending: None,
                events: VecDeque::from([MediaEvent::Format(format)]),
                permitted: control_permitted && context.want_control,
                control_granted: control_permitted && context.want_control,
                admitting_input: false,
                resume_pending: false,
                last_resume_sequence: 0,
                last_sent_sequence: 0,
                sent_input: false,
                release_sequence: None,
                release_deadline: None,
                last_release: None,
                host_stop: None,
                request_keyframe: false,
                failure: None,
                ended: false,
                joined: false,
                stop_errors: Vec::new(),
            };
            if *context.stop.borrow() {
                return Err(StartFailure {
                    message: "Desktop viewing was cancelled".into(),
                    cleanup: Some(Box::new(media)),
                });
            }
            Ok(StartedViewer {
                media: Box::new(media),
                answer,
            })
        })
    }
}

/// Provider media uses logical loopback candidates and performs no NIC discovery.
fn provider_route_config(
    candidates: &[SocketAddr],
    profile: u32,
) -> Result<TransportConfig, String> {
    if candidates.len() != 1
        || candidates[0].ip() != IpAddr::V4(Ipv4Addr::LOCALHOST)
        || candidates[0].port() == 0
    {
        return Err("The host did not supply a valid Provider media candidate".into());
    }
    Ok(TransportConfig {
        bind_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        peer_routes: candidates.to_vec(),
        h264_profile_level_id: profile,
        initial_bitrate_bps: 4_000_000,
    })
}

/// Connecting a local UDP socket selects a local route; no datagram is sent.
async fn local_route(candidates: &[SocketAddr]) -> Result<(SocketAddr, Vec<SocketAddr>), String> {
    if candidates.is_empty()
        || candidates.len() > 16
        || candidates
            .iter()
            .any(|addr| addr.port() == 0 || addr.ip().is_unspecified() || addr.ip().is_multicast())
    {
        return Err("The host did not supply a usable media route".into());
    }
    for candidate in candidates {
        let wildcard = match candidate {
            SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        };
        let Ok(socket) = UdpSocket::bind(SocketAddr::new(wildcard, 0)).await else {
            continue;
        };
        if socket.connect(candidate).await.is_err() {
            continue;
        }
        let Ok(mut local) = socket.local_addr() else {
            continue;
        };
        if local.ip().is_unspecified() || local.ip().is_multicast() {
            continue;
        }
        let routes = candidates
            .iter()
            .copied()
            .filter(|route| route.is_ipv4() == local.is_ipv4())
            .collect();
        local.set_port(0);
        return Ok((local, routes));
    }
    Err("No local route to the host's media address is available".into())
}

pub(crate) fn h264_profile_level_id(sps: &[u8]) -> Result<u32, String> {
    let nal = if let Some(nal) = sps.strip_prefix(&[0, 0, 0, 1]) {
        nal
    } else if let Some(nal) = sps.strip_prefix(&[0, 0, 1]) {
        nal
    } else {
        return Err("The host supplied an invalid H.264 configuration".into());
    };
    if nal.len() < 4 || nal[0] & 0x1f != 7 || nal[1] == 0 || nal[3] == 0 {
        return Err("The host supplied an invalid H.264 configuration".into());
    }
    Ok((u32::from(nal[1]) << 16) | (u32::from(nal[2]) << 8) | u32::from(nal[3]))
}

struct PendingControl {
    packet: InputPacket,
    bytes: Vec<u8>,
}

struct HostStopReceipt {
    stop_id: u64,
    sequence: u64,
    acknowledgement: Vec<u8>,
    acknowledgement_queued: bool,
    acknowledgement_pending: bool,
    confirmed: bool,
    deadline: tokio::time::Instant,
}

struct ViewerMedia {
    binding: StreamBinding,
    transport: TransportSession,
    state: watch::Receiver<TransportState>,
    feedback: watch::Receiver<EncoderFeedback>,
    input: InputQueue,
    pending: Option<PendingControl>,
    events: VecDeque<MediaEvent>,
    permitted: bool,
    control_granted: bool,
    admitting_input: bool,
    resume_pending: bool,
    last_resume_sequence: u64,
    last_sent_sequence: u64,
    sent_input: bool,
    release_sequence: Option<u64>,
    release_deadline: Option<tokio::time::Instant>,
    last_release: Option<InputReleaseReport>,
    host_stop: Option<HostStopReceipt>,
    request_keyframe: bool,
    failure: Option<String>,
    ended: bool,
    joined: bool,
    stop_errors: Vec<String>,
}

impl ViewerMedia {
    fn publish_control(&mut self, active: bool) {
        self.events
            .retain(|event| !matches!(event, MediaEvent::ControlPermission { .. }));
        self.events.push_back(MediaEvent::ControlPermission {
            permitted: self.permitted,
            active,
        });
    }

    fn control_ready(&self) -> bool {
        !self.ended
            && matches!(*self.state.borrow(), TransportState::Connected)
            && self.feedback.borrow().control_ready
    }

    fn fail(&mut self, message: String) -> String {
        self.admitting_input = false;
        self.ended = true;
        self.failure = Some(message.clone());
        message
    }

    /// Sequence is assigned only when ready. A readiness race retains the exact
    /// packet; subsequent events cannot advance past that unsent sequence.
    fn flush_input(&mut self) -> Result<(), String> {
        if self.host_stop.is_some() || !self.control_ready() || self.release_sequence.is_some() {
            return Ok(());
        }
        for _ in 0..16 {
            if self.pending.is_none() {
                let Some(packet) = self.input.pop(Instant::now()).map_err(|e| e.to_string())?
                else {
                    break;
                };
                let bytes =
                    serde_json::to_vec(&packet).map_err(|_| "Could not encode desktop input")?;
                if bytes.len() > MAX_INPUT_BYTES {
                    return Err("Desktop input exceeds its limit".into());
                }
                self.pending = Some(PendingControl { packet, bytes });
            }
            let pending = self.pending.as_ref().expect("pending input prepared");
            match self
                .transport
                .send_control(&self.binding, pending.bytes.clone())
            {
                Ok(()) => {
                    let pending = self.pending.take().expect("sent pending input");
                    self.last_sent_sequence = pending.packet.sequence;
                    if matches!(pending.packet.input, InputEvent::Resume) {
                        self.last_resume_sequence = pending.packet.sequence;
                        self.resume_pending = false;
                    }
                    if matches!(pending.packet.input, InputEvent::ReleaseAll) {
                        self.release_sequence = Some(pending.packet.sequence);
                        self.release_deadline =
                            Some(tokio::time::Instant::now() + RELEASE_ACK_WAIT);
                        break;
                    } else if !matches!(pending.packet.input, InputEvent::Heartbeat) {
                        self.sent_input = true;
                    }
                }
                Err(_)
                    if !self.feedback.borrow().control_ready
                        && matches!(
                            *self.state.borrow(),
                            TransportState::Connected | TransportState::Negotiating
                        ) =>
                {
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn accept_reply(&mut self, bytes: &[u8]) -> Result<Option<InputReleaseReport>, String> {
        let reply = decode_reply(bytes)?;
        let reply = match reply {
            ControlReply::HostStopping {
                stop_id,
                sequence,
                report,
            } => {
                self.accept_host_stopping(stop_id, sequence, report)?;
                return Ok(None);
            }
            ControlReply::HostStopConfirmed { stop_id, sequence } => {
                let receipt = self
                    .host_stop
                    .as_mut()
                    .ok_or("Unexpected host stop confirmation")?;
                if receipt.stop_id != stop_id
                    || receipt.sequence != sequence
                    || !receipt.acknowledgement_queued
                {
                    return Err("Unexpected host stop confirmation".into());
                }
                receipt.confirmed = true;
                return Ok(None);
            }
            reply => reply,
        };
        if self.host_stop.is_some() {
            return Err("Unexpected control reply after the host stopped input".into());
        }
        if let ControlReply::ControlState {
            sequence,
            permitted,
            active,
        } = reply
        {
            // Buffered state updates cannot reactivate control after closure;
            // release receipts on this immutable session remain useful proof.
            if !matches!(*self.state.borrow(), TransportState::Connected) {
                return Ok(None);
            }
            self.accept_control_state(sequence, permitted, active)?;
            return Ok(None);
        }
        let ControlReply::InputReleased { sequence, report } = reply else {
            unreachable!()
        };
        if self.release_sequence != Some(sequence) {
            return Err("Unexpected desktop input release acknowledgement".into());
        }
        self.release_sequence = None;
        self.release_deadline = None;
        if release_complete(&report) {
            self.sent_input = false;
        } else {
            self.fail("The host could not release all remote input".into());
        }
        self.last_release = Some(report.clone());
        Ok(Some(report))
    }

    fn accept_host_stopping(
        &mut self,
        stop_id: u64,
        sequence: u64,
        report: InputReleaseReport,
    ) -> Result<(), String> {
        if sequence > self.last_sent_sequence {
            return Err("The host stop receipt exceeds the sent input sequence".into());
        }
        if let Some(receipt) = &mut self.host_stop {
            let same_report = self.last_release.as_ref().is_some_and(|previous| {
                previous.released_keys == report.released_keys
                    && previous.released_buttons == report.released_buttons
                    && previous.unreleased_keys == report.unreleased_keys
                    && previous.unreleased_buttons == report.unreleased_buttons
                    && previous.unreleased_transient == report.unreleased_transient
                    && previous.errors == report.errors
            });
            if receipt.stop_id != stop_id || receipt.sequence != sequence || !same_report {
                return Err("The host changed its terminal input release receipt".into());
            }
            receipt.acknowledgement_pending = true;
            return Ok(());
        }
        let acknowledgement = encode_ack(&ControlAck::HostStopped { stop_id, sequence })?;
        // Mark intent before sending the ACK: the host can close its route as
        // soon as it receives that ACK, before we consume HostStopConfirmed.
        // Confirmation/release errors remain independently mandatory below.
        self.transport.expect_peer_stop(&self.binding)?;
        self.host_stop = Some(HostStopReceipt {
            stop_id,
            sequence,
            acknowledgement,
            acknowledgement_queued: false,
            acknowledgement_pending: true,
            confirmed: false,
            deadline: tokio::time::Instant::now() + HOST_STOP_CONFIRM_WAIT,
        });
        // The host has closed input admission. Late queued input is discarded,
        // and its terminal report supersedes a simultaneous ReleaseAll wait.
        self.input = InputQueue::default();
        self.pending = None;
        self.release_sequence = None;
        self.release_deadline = None;
        self.admitting_input = false;
        self.resume_pending = false;
        self.permitted = false;
        self.sent_input = false;
        self.request_keyframe = false;
        self.last_release = Some(report.clone());
        if !release_complete(&report) {
            let warning = "The host reported incomplete remote input release".to_owned();
            if !self.stop_errors.contains(&warning) {
                self.stop_errors.push(warning);
            }
        }
        self.events.clear();
        // Close the controller's input admission before publishing the report.
        self.publish_control(false);
        self.events.push_back(MediaEvent::InputReleased(report));
        Ok(())
    }

    fn host_stop_delivery_failed(&mut self, error: String) -> String {
        if !self.stop_errors.contains(&error) {
            self.stop_errors.push(error.clone());
        }
        self.fail(error)
    }

    fn queue_host_stop_ack(&mut self) -> Result<(), String> {
        let Some(receipt) = &self.host_stop else {
            return Ok(());
        };
        if receipt.confirmed || !receipt.acknowledgement_pending {
            return Ok(());
        }
        if !self.control_ready() {
            return Ok(());
        }
        self.transport
            .send_control(&self.binding, receipt.acknowledgement.clone())?;
        let receipt = self.host_stop.as_mut().expect("retained host stop receipt");
        receipt.acknowledgement_queued = true;
        receipt.acknowledgement_pending = false;
        Ok(())
    }

    async fn await_host_stop_confirmation(&mut self) -> Result<(), String> {
        let mut expired_replies = 0;
        loop {
            let Some(receipt) = &self.host_stop else {
                return Ok(());
            };
            if receipt.confirmed {
                return self.await_host_stop_peer_closure().await;
            }
            let deadline = receipt.deadline;
            let expired = tokio::time::Instant::now() >= deadline;
            if self.ended || expired_replies >= 32 {
                return Err(self.host_stop_delivery_failed(
                    "Host input release was reported, but receipt delivery was not confirmed"
                        .into(),
                ));
            }
            if !expired && let Err(error) = self.queue_host_stop_ack() {
                return Err(self.host_stop_delivery_failed(format!(
                    "Host stop receipt delivery failed: {error}",
                )));
            }
            tokio::select! {
                // Consume an already-delivered confirmation before observing
                // the peer closure that immediately follows its send.
                biased;
                bytes = self.transport.next_retained_control() => {
                    let Some(bytes) = bytes else {
                        return Err(self.host_stop_delivery_failed(
                            "The control channel closed before host stop receipt delivery was confirmed".into(),
                        ));
                    };
                    if expired { expired_replies += 1; }
                    if let Err(error) = self.accept_reply(&bytes) {
                        return Err(self.host_stop_delivery_failed(error));
                    }
                }
                changed = self.state.changed() => {
                    let disconnected = changed.is_err()
                        || matches!(*self.state.borrow_and_update(), TransportState::Closed | TransportState::Failed(_));
                    if disconnected {
                        return Err(self.host_stop_delivery_failed(
                            "The connection ended before host stop receipt delivery was confirmed".into(),
                        ));
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(self.host_stop_delivery_failed(
                        "Host input release was reported, but receipt delivery was not confirmed".into(),
                    ));
                },
                _ = tokio::time::sleep(Duration::from_millis(8)) => {},
            }
        }
    }

    async fn await_host_stop_peer_closure(&mut self) -> Result<(), String> {
        let deadline = self
            .host_stop
            .as_ref()
            .expect("retained confirmed host stop receipt")
            .deadline;
        loop {
            // Keep the RTC worker alive for protocol acknowledgements. A closed
            // association proves closure, not the reason the peer closed it.
            let state = self.state.borrow_and_update().clone();
            match state {
                TransportState::Closed => return Ok(()),
                TransportState::Failed(error) => {
                    if !self.expected_terminal_close(&error) && !self.stop_errors.contains(&error) {
                        self.stop_errors.push(error);
                    }
                    return Ok(());
                }
                TransportState::Negotiating | TransportState::Connected => {}
            }
            tokio::select! {
                biased;
                changed = self.state.changed() => {
                    if changed.is_err() {
                        return Err(self.host_stop_delivery_failed(
                            "Host stop was confirmed, but the transport owner ended before closure was observed".into(),
                        ));
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(self.host_stop_delivery_failed(
                        "Host stop was confirmed, but peer connection closure was not observed".into(),
                    ));
                }
            }
        }
    }

    fn expected_terminal_close(&self, error: &str) -> bool {
        // This marker says the RTC association closed, not why. Only a complete
        // application handshake makes that observed closure expected here.
        error == "desktop media connection closed"
            && self
                .host_stop
                .as_ref()
                .is_some_and(|receipt| receipt.confirmed)
    }

    fn accept_control_state(
        &mut self,
        sequence: u64,
        permitted: bool,
        active: bool,
    ) -> Result<(), String> {
        if sequence > self.last_sent_sequence || (permitted && !self.control_granted) {
            return Err("Unexpected remote control state".into());
        }
        // A delayed idle/release status must not undo a newer explicit Resume.
        // Host revocation always closes admission, regardless of sequence age.
        if permitted
            && self.permitted
            && !active
            && (self.resume_pending || sequence < self.last_resume_sequence)
        {
            return Ok(());
        }
        self.permitted = self.control_granted && permitted;
        if active {
            if self.admitting_input && !self.resume_pending && sequence == self.last_resume_sequence
            {
                self.publish_control(true);
            }
            return Ok(());
        }
        self.admitting_input = false;
        self.resume_pending = false;
        if self.release_sequence.is_none()
            && (self.sent_input || !self.input.is_empty() || self.pending.is_some())
        {
            if self
                .pending
                .as_ref()
                .is_some_and(|pending| !matches!(pending.packet.input, InputEvent::ReleaseAll))
            {
                return Err(
                    self.fail("Remote control paused while an input packet was stalled".into())
                );
            }
            self.last_release = None;
            self.input.pause().map_err(|error| error.to_string())?;
        }
        self.publish_control(false);
        Ok(())
    }

    async fn close_transport(&mut self) {
        self.admitting_input = false;
        self.ended = true;
        // stop retains its join handle across cancellation; completion means
        // the owned task has joined even if its final result is an error.
        if !self.joined {
            if let Err(error) = self.transport.stop().await
                && !self.expected_terminal_close(&error)
                && !self.stop_errors.contains(&error)
            {
                self.stop_errors.push(error);
            }
            self.joined = true;
        }
    }

    async fn pause(&mut self) -> Result<InputReleaseReport, String> {
        self.admitting_input = false;
        self.resume_pending = false;
        if self.host_stop.is_some() {
            let _ = self.await_host_stop_confirmation().await;
            return Ok(self
                .last_release
                .clone()
                .expect("retained terminal release report"));
        }
        if let Some(report) = self
            .last_release
            .as_ref()
            .filter(|report| !release_complete(report))
        {
            return Ok(report.clone());
        }
        if !self.control_granted {
            let report = InputReleaseReport::default();
            self.last_release = Some(report.clone());
            return Ok(report);
        }
        if !self.sent_input
            && self.release_sequence.is_none()
            && self.pending.is_none()
            && self.input.is_empty()
        {
            let report = InputReleaseReport::default();
            self.last_release = Some(report.clone());
            return Ok(report);
        }
        if self.ended {
            if self.last_release.is_none() {
                self.last_release = Some(unconfirmed_release(
                    "The connection closed before remote input release was confirmed",
                ));
            }
            return Err("The connection closed before remote input release was confirmed".into());
        }
        // An assigned but unsent key press must never be replayed after focus
        // loss. Closing the channel makes the host run its own release path.
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| !matches!(pending.packet.input, InputEvent::ReleaseAll))
        {
            let error = "Remote input release was not confirmed after the control channel stalled"
                .to_owned();
            self.last_release = Some(unconfirmed_release(&error));
            self.close_transport().await;
            return Err(error);
        }
        if self.release_sequence.is_none() {
            self.last_release = None;
            self.input.pause().map_err(|e| e.to_string())?;
        }
        let deadline = self
            .release_deadline
            .unwrap_or_else(|| tokio::time::Instant::now() + RELEASE_ACK_WAIT);
        loop {
            if self.host_stop.is_some() {
                let _ = self.await_host_stop_confirmation().await;
                return Ok(self
                    .last_release
                    .clone()
                    .expect("retained terminal release report"));
            }
            if let Err(error) = self.flush_input() {
                self.last_release = Some(unconfirmed_release(&error));
                self.close_transport().await;
                return Err(error);
            }
            if self.release_sequence.is_none()
                && let Some(report) = self.last_release.clone()
            {
                return Ok(report);
            }
            tokio::select! {
                biased;
                bytes = self.transport.next_retained_control() => {
                    match bytes {
                        Some(bytes) => match self.accept_reply(&bytes) {
                            Ok(Some(report)) => return Ok(report),
                            Ok(None) => {},
                            Err(error) => {
                                self.last_release = Some(unconfirmed_release(&error));
                                self.close_transport().await;
                                return Err(error);
                            }
                        },
                        None => {
                            let error = "The connection closed before remote input release was confirmed".to_owned();
                            self.last_release = Some(unconfirmed_release(&error));
                            self.close_transport().await;
                            return Err(error);
                        }
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let error = "Remote input release was not confirmed before the connection closed".to_owned();
                    self.last_release = Some(unconfirmed_release(&error));
                    self.close_transport().await;
                    return Err(error);
                }
                _ = tokio::time::sleep(Duration::from_millis(8)) => {}
            }
        }
    }
}

fn unconfirmed_release(error: &str) -> InputReleaseReport {
    InputReleaseReport {
        errors: vec![error.to_owned()],
        ..InputReleaseReport::default()
    }
}

fn release_complete(report: &InputReleaseReport) -> bool {
    report.errors.is_empty()
        && report.unreleased_keys == 0
        && report.unreleased_buttons == 0
        && report.unreleased_transient == 0
}

impl LiveMedia for ViewerMedia {
    fn next_event(&mut self) -> BoxFuture<'_, Result<MediaEvent, String>> {
        Box::pin(async move {
            loop {
                if let Some(event) = self.events.pop_front() {
                    return Ok(event);
                }
                if let Some(error) = self.failure.take() {
                    return Ok(MediaEvent::Failed(error));
                }
                if self.ended {
                    return Ok(MediaEvent::Ended);
                }
                if self.host_stop.is_some() {
                    return match self.await_host_stop_confirmation().await {
                        Ok(()) => {
                            self.ended = true;
                            Ok(MediaEvent::Ended)
                        }
                        Err(error) => Ok(MediaEvent::Failed(error)),
                    };
                }
                if let Err(error) = self.flush_input() {
                    self.fail(error.clone());
                    return Ok(MediaEvent::Failed(error));
                }
                if self.request_keyframe {
                    self.transport.request_keyframe(&self.binding).await?;
                    self.request_keyframe = false;
                }
                let release_deadline = self.release_deadline;
                tokio::select! {
                    // A queued terminal receipt remains evidence even when the
                    // connection or media queue becomes closed in the same poll.
                    biased;
                    bytes = self.transport.next_retained_control() => {
                        match bytes {
                            Some(bytes) => if let Some(report) = self.accept_reply(&bytes)? {
                                return Ok(MediaEvent::InputReleased(report));
                            },
                            None => { self.ended = true; return Ok(MediaEvent::Ended); }
                        }
                    }
                    _ = tokio::time::sleep_until(release_deadline.unwrap_or_else(tokio::time::Instant::now)), if release_deadline.is_some() => {
                        let error = "Remote input release acknowledgement timed out".to_owned();
                        self.last_release = Some(unconfirmed_release(&error));
                        self.fail(error.clone());
                        self.close_transport().await;
                        return Ok(MediaEvent::Failed(error));
                    }
                    frame = self.transport.next_frame() => {
                        return match frame? {
                            Some(frame) => Ok(MediaEvent::Frame(frame)),
                            None => { self.ended = true; Ok(MediaEvent::Ended) }
                        };
                    }
                    changed = self.state.changed() => {
                        if changed.is_err() { self.ended = true; return Ok(MediaEvent::Ended); }
                        let state = self.state.borrow_and_update().clone();
                        match state {
                            TransportState::Connected => return Ok(MediaEvent::Connected),
                            TransportState::Closed => { self.ended = true; return Ok(MediaEvent::Ended); },
                            TransportState::Failed(error) => {
                                self.admitting_input = false;
                                self.ended = true;
                                return Ok(MediaEvent::Failed(error));
                            },
                            TransportState::Negotiating => {}
                        }
                    }
                    changed = self.feedback.changed() => {
                        if changed.is_err() { self.ended = true; return Ok(MediaEvent::Ended); }
                        let ready = self.feedback.borrow_and_update().control_ready && self.permitted;
                        return Ok(MediaEvent::ControlReady(ready));
                    }
                    _ = tokio::time::sleep(Duration::from_millis(8)) => {}
                }
            }
        })
    }

    fn apply_answer(&mut self, _answer: Description) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Err("A desktop viewer cannot accept an answer".into()) })
    }

    fn try_input(&mut self, payload: Vec<u8>) -> InputAdmission {
        if self.host_stop.is_some() || self.ended || self.failure.is_some() {
            return InputAdmission::Closed("Desktop viewing has ended".into());
        }
        if payload.is_empty() || payload.len() > MAX_INPUT_BYTES {
            return InputAdmission::Closed(self.fail("Desktop input exceeds its limit".into()));
        }
        let event: InputEvent = match serde_json::from_slice(&payload) {
            Ok(event) => event,
            Err(_) => return InputAdmission::Closed(self.fail("Invalid desktop input".into())),
        };
        if matches!(event, InputEvent::Resume) {
            return match self.resume_control() {
                Ok(()) => InputAdmission::Accepted,
                Err(_) => InputAdmission::NotReady,
            };
        }
        if matches!(event, InputEvent::ReleaseAll) {
            self.admitting_input = false;
            self.resume_pending = false;
            if !self.control_granted {
                return InputAdmission::Accepted;
            }
            if self.release_sequence.is_some()
                || self
                    .pending
                    .as_ref()
                    .is_some_and(|pending| matches!(pending.packet.input, InputEvent::ReleaseAll))
            {
                return InputAdmission::Accepted;
            }
            if self.pending.is_some() {
                return InputAdmission::Closed(
                    self.fail("Desktop input release requires closing a stalled channel".into()),
                );
            }
            self.last_release = None;
            return match self.input.pause() {
                Ok(()) => InputAdmission::Accepted,
                Err(error) => InputAdmission::Closed(self.fail(error.to_string())),
            };
        }
        if !self.permitted || !self.admitting_input || !self.control_ready() {
            return InputAdmission::NotReady;
        }
        match self.input.push(event) {
            Ok(()) => InputAdmission::Accepted,
            Err(error) => InputAdmission::Closed(self.fail(error.to_string())),
        }
    }

    fn request_keyframe(&mut self) -> Result<(), String> {
        if self.ended {
            return Err("Desktop viewing has ended".into());
        }
        self.request_keyframe = true;
        Ok(())
    }

    fn resume_control(&mut self) -> Result<(), String> {
        if !self.permitted
            || !self.control_ready()
            || self.release_sequence.is_some()
            || self.failure.is_some()
            || (!self.admitting_input && !self.input.is_empty())
        {
            return Err("Remote control is not ready".into());
        }
        if self.admitting_input {
            return Ok(());
        }
        self.input
            .push(InputEvent::Resume)
            .map_err(|error| error.to_string())?;
        self.last_release = None;
        self.admitting_input = true;
        self.resume_pending = true;
        Ok(())
    }

    fn pause_control(&mut self) -> BoxFuture<'_, Result<InputReleaseReport, String>> {
        Box::pin(async move {
            let report = self.pause().await;
            self.publish_control(false);
            report
        })
    }

    fn stop(&mut self) -> BoxFuture<'_, ShutdownReport> {
        Box::pin(async move {
            if self.host_stop.is_some() && !self.joined {
                let _ = self.await_host_stop_confirmation().await;
            }
            if !self.joined
                && !self.ended
                && (self.sent_input || self.release_sequence.is_some() || self.pending.is_some())
                && let Err(error) = self.pause().await
                && !self.stop_errors.contains(&error)
            {
                self.stop_errors.push(error);
            }
            if self.sent_input && self.last_release.is_none() {
                let error =
                    "The connection closed before remote input release was confirmed".to_owned();
                self.last_release = Some(unconfirmed_release(&error));
                if !self.stop_errors.contains(&error) {
                    self.stop_errors.push(error);
                }
            }
            self.close_transport().await;
            ShutdownReport {
                joined: self.joined,
                cleanup_pending: false,
                input_release: self.last_release.clone(),
                errors: self.stop_errors.clone(),
            }
        })
    }
}

#[cfg(test)]
#[path = "viewer_backend_tests.rs"]
mod lifecycle_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_comes_from_actual_sps_not_resolution_guess() {
        assert_eq!(
            h264_profile_level_id(&[0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x20]).unwrap(),
            0x42e020
        );
        assert_eq!(
            h264_profile_level_id(&[0, 0, 1, 0x67, 0x64, 0, 0x29]).unwrap(),
            0x640029
        );
        assert!(h264_profile_level_id(&[0, 0, 1, 0x68, 0x42, 0, 0x1f]).is_err());
        assert!(h264_profile_level_id(&[0x67, 0x42, 0, 0x1f]).is_err());
    }

    #[test]
    fn unconfirmed_release_is_not_a_successful_cleanup_report() {
        let report = unconfirmed_release("No acknowledgement");
        assert_eq!(report.errors, vec!["No acknowledgement"]);
        assert_eq!(report.released_keys, 0);
        assert_eq!(report.released_buttons, 0);
    }
}
