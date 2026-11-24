//! Staged unprivileged exit-host frontend. No TUN, nft, elevated GUI or Provider token in IPC.
//! Integrate as a centeral-vpn module with helper_protocol/helper_launcher modules from helper01.
use crate::helper_launcher::{ChildCompletion, HelperChild, launch_with_ordinary_consent};
use crate::helper_protocol as local;
use crate::host_packet_io::{HostPacketIo, register_original};
use crate::negotiation::{Control, HostNegotiation};
use centeral_sdk::vpn::{
    AdmittedVpnSession, ExitDestinationPolicy, ExitNodeGrant, PROTOCOL, PacketDirection, VpnError,
};
use centeral_sdk::vpn_packet_lane::{
    IncomingVpnPacketAdmission, IncomingVpnPacketApproval, MAX_PACKETS,
};
use centeral_sdk::{
    Client,
    protocol::{Event, SessionPeerRecord, SessionRecord, SessionStatus, SessionTransport},
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::future::Future;
use std::io::{self, Write};
#[cfg(test)]
use std::net::Ipv4Addr;
use std::net::{IpAddr, Shutdown};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
type Result<T> = std::result::Result<T, String>;

pub struct HelperExitRequest {
    /// Must already be pinned to the exact authenticated foreground Provider.
    pub client: Arc<Client>,
    pub owner_account: String,
    /// Actual Requested event, not a caller-fabricated Open record.
    pub session: SessionRecord,
    pub peer: SessionPeerRecord,
    pub grant: ExitNodeGrant,
    pub mtu: u16,
    pub dns: Vec<IpAddr>,
    /// Opt in only with an explicitly configured root-owned ULA pool.
    pub enable_ipv6: bool,
    /// Unique already-created owned approval directory. No credentials are written here.
    pub audit_directory: PathBuf,
}
impl HelperExitRequest {
    pub(super) fn local_open(
        &self,
        request_nonce: [u8; 16],
        access: local::Access,
        lifetime_seconds: u32,
    ) -> local::OpenRequest {
        local::OpenRequest {
            request_nonce,
            access,
            mtu: self.mtu,
            lifetime_seconds,
            dns: self.dns.clone(),
            ipv6: self.enable_ipv6,
            dns_service: self.grant.dns_service.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum HelperExitPhase {
    CheckingOwner,
    AwaitingSystemAuthorization,
    Reserving,
    Accepting,
    Activating,
    Negotiating,
    Forwarding,
    Closing,
    CleanupPending {
        session_confirmed: bool,
        helper_confirmed: bool,
        audit_confirmed: bool,
    },
    WaitingForChild,
    Finished,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HelperExitOutcome {
    pub session_id: String,
    pub terminal_error: Option<String>,
    pub session_cleanup_confirmed: bool,
    pub helper_started: bool,
    /// Separate proof: this owner never queued Activate, and the actual child has exited.
    /// This is not a synthetic Closed receipt or successful VPN start.
    pub network_never_activated: bool,
    pub helper_closed_receipt: Option<local::CleanupOutcome>,
    pub helper_exit_code: Option<i32>,
    pub child_wait_observed: bool,
    pub audit_confirmed: bool,
    pub denied_packets: u64,
}
impl HelperExitOutcome {
    pub fn clean(&self) -> bool {
        self.session_cleanup_confirmed
            && (!self.helper_started
                || ((self.network_never_activated
                    || self
                        .helper_closed_receipt
                        .as_ref()
                        .is_some_and(local::CleanupOutcome::complete))
                    && self.child_wait_observed))
            && self.audit_confirmed
    }
}
/// Cloneable UI controls; the separate join owner is never cloned or held under a UI mutex.
#[derive(Clone)]
pub struct HelperExitControl {
    stop: watch::Sender<bool>,
    retry: mpsc::Sender<()>,
    progress: watch::Receiver<HelperExitPhase>,
}
impl HelperExitControl {
    pub fn request_stop(&self) {
        self.stop.send_replace(true);
    }
    pub fn request_retry_cleanup(&self) -> Result<()> {
        self.retry
            .try_send(())
            .map_err(|_| "VPN cleanup retry is already queued or the owner has closed".into())
    }
    pub fn subscribe(&self) -> watch::Receiver<HelperExitPhase> {
        self.progress.clone()
    }
}
/// Retain in the app lifecycle. A cancelled UI await never discards the owned task.
#[must_use = "request stop and join; cleanup-pending remains a live owned operation"]
pub struct HelperExitOwner {
    stop: watch::Sender<bool>,
    retry: mpsc::Sender<()>,
    progress: watch::Receiver<HelperExitPhase>,
    task: Option<JoinHandle<HelperExitOutcome>>,
    completion: Option<Result<HelperExitOutcome>>,
}
impl HelperExitOwner {
    /// Caller invokes only from explicit user approval, never from a visible tab or saved grant.
    pub fn spawn(request: HelperExitRequest) -> Result<Self> {
        if request.session.status != SessionStatus::Requested
            || request.session.protocol != PROTOCOL
            || request.session.transport != SessionTransport::Datagram
            || request.peer.initiated_by_local
            || request.peer.session_id != request.session.id
            || request.session.owner_app != request.client.app_id()
            || request.grant.account_public_key != request.peer.account_public_key
            || request.grant.device_id != request.peer.device_id
            || !matches!(
                request.client.app_id(),
                "com.smallthingz.centeral.network" | "com.smallthingz.centeral.network.qa"
            )
            || !request.audit_directory.is_absolute()
            || !request.audit_directory.is_dir()
        {
            return Err("VPN host approval does not name one exact pending request".into());
        }
        if request
            .audit_directory
            .join("helper-open-intent.json")
            .exists()
            || request
                .audit_directory
                .join("provider-accept-intent.json")
                .exists()
        {
            return Err("This VPN approval already has a dispatched or uncertain operation".into());
        }
        let (stop, stopped) = watch::channel(false);
        let (retry, retries) = mpsc::channel(1);
        let (progress_tx, progress) = watch::channel(HelperExitPhase::CheckingOwner);
        let task = tokio::spawn(worker(request, stopped, retries, progress_tx));
        Ok(Self {
            stop,
            retry,
            progress,
            task: Some(task),
            completion: None,
        })
    }
    pub fn control_handle(&self) -> HelperExitControl {
        HelperExitControl {
            stop: self.stop.clone(),
            retry: self.retry.clone(),
            progress: self.progress.clone(),
        }
    }
    pub fn subscribe(&self) -> watch::Receiver<HelperExitPhase> {
        self.progress.clone()
    }
    pub fn request_stop(&self) {
        self.stop.send_replace(true);
    }
    pub fn request_retry_cleanup(&self) -> Result<()> {
        self.retry
            .try_send(())
            .map_err(|_| "VPN cleanup retry is already queued or the owner has closed".into())
    }
    pub fn is_joined(&self) -> bool {
        self.task.is_none() && self.completion.is_some()
    }
    pub async fn join(&mut self) -> Result<HelperExitOutcome> {
        if let Some(task) = self.task.as_mut() {
            let result = task
                .await
                .map_err(|_| "VPN frontend owner did not terminate normally".into());
            self.task.take();
            self.completion = Some(result);
        }
        self.completion
            .clone()
            .unwrap_or_else(|| Err("VPN frontend has no terminal observation".into()))
    }
}
impl Drop for HelperExitOwner {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

struct WriteFrame {
    bytes: Vec<u8>,
    offset: usize,
    deadline: Option<Instant>,
}
/// One task owns this decoder and write offset. There is no cancel/restart write_all operation.
struct HelperChannel {
    socket: UnixStream,
    shutdown: StdUnixStream,
    decoder: local::Decoder,
    write: Option<WriteFrame>,
    controls_out: VecDeque<Vec<u8>>,
    packets_out: VecDeque<Vec<u8>>,
    controls_in: VecDeque<local::HelperControl>,
    packets_in: VecDeque<Vec<u8>>,
    lease: Option<local::LeaseId>,
    ping: u64,
    next_ping: Instant,
    last_pong: u64,
    closed: Option<local::CleanupOutcome>,
    pending: Option<local::CleanupOutcome>,
    fault: Option<String>,
    eof: bool,
    forwarding: bool,
    closing: bool,
    stop: watch::Receiver<bool>,
    expires_at: u64,
}
impl HelperChannel {
    fn new(
        socket: StdUnixStream,
        stop: watch::Receiver<bool>,
        expires_at: u64,
    ) -> io::Result<Self> {
        let shutdown = socket.try_clone()?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket: UnixStream::from_std(socket)?,
            shutdown,
            decoder: local::Decoder::default(),
            write: None,
            controls_out: VecDeque::new(),
            packets_out: VecDeque::new(),
            controls_in: VecDeque::new(),
            packets_in: VecDeque::new(),
            lease: None,
            ping: 0,
            next_ping: Instant::now(),
            last_pong: 0,
            closed: None,
            pending: None,
            fault: None,
            eof: false,
            forwarding: false,
            closing: false,
            stop,
            expires_at,
        })
    }
    fn control(&mut self, control: local::ClientControl) -> Result<()> {
        if (self.closing || self.closed.is_some() || self.pending.is_some())
            && matches!(
                control,
                local::ClientControl::Open(_) | local::ClientControl::Activate { .. }
            )
        {
            return Err("VPN helper setup was cancelled".into());
        }
        if self.controls_out.len() >= 8 || self.fault.is_some() || self.eof {
            return Err("Helper control channel unavailable".into());
        }
        self.controls_out.push_back(
            local::Frame::Client(control)
                .encode()
                .map_err(|e| e.to_string())?,
        );
        Ok(())
    }
    fn packet(&mut self, packet: Vec<u8>) -> Result<bool> {
        if !self.forwarding || self.fault.is_some() || self.eof {
            return Err("Helper packet channel is not active".into());
        }
        if self.packets_out.len() >= 64 {
            return Ok(false);
        }
        self.packets_out.push_back(
            local::Frame::Packet(packet)
                .encode()
                .map_err(|e| e.to_string())?,
        );
        Ok(true)
    }
    fn poison(&mut self, reason: &str) -> Result<()> {
        self.fault.get_or_insert_with(|| reason.into());
        // Ordinary EOF is the only fallback after a partial/failed write. Never reuse that stream.
        let _ = self.shutdown.shutdown(Shutdown::Both);
        Err(reason.into())
    }
    fn poll_io(&mut self) -> Result<()> {
        if let Some(reason) = &self.fault {
            return Err(reason.clone());
        }
        if self.eof {
            return Err("Helper channel ended".into());
        }
        if !self.closing
            && (*self.stop.borrow() || now().map_or(true, |now| now >= self.expires_at))
        {
            self.begin_close()?;
        }
        let mut bytes = [0u8; local::MAX_PACKET + 8];
        for _ in 0..32 {
            match self.socket.try_read(&mut bytes) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(count) => {
                    let frames = self
                        .decoder
                        .push(&bytes[..count])
                        .map_err(|e| e.to_string());
                    let frames = match frames {
                        Ok(frames) => frames,
                        Err(_) => return self.poison("Helper frame stream is invalid"),
                    };
                    for frame in frames {
                        match frame {
                            local::Frame::Helper(control) => {
                                if self.controls_in.len() >= 8 {
                                    return self.poison("Helper control queue exceeded its bound");
                                }
                                self.controls_in.push_back(control);
                            }
                            local::Frame::Packet(packet) => {
                                if self.forwarding && self.packets_in.len() < 64 {
                                    self.packets_in.push_back(packet);
                                }
                            }
                            local::Frame::Client(_) => {
                                return self.poison("Helper sent a frontend command");
                            }
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return self.poison("Helper socket read failed"),
            }
        }
        self.process_aux_controls()?;
        if self.closed.is_some() {
            return Ok(());
        }
        if self.eof {
            if self.decoder.partial_frame() {
                return self.poison("Helper ended inside a frame");
            }
            return Ok(()); // allow callers to consume a Closed receipt immediately preceding EOF
        }
        if let Some(lease_id) = self.lease
            && self.closed.is_none()
            && Instant::now() >= self.next_ping
        {
            self.ping = self
                .ping
                .checked_add(1)
                .ok_or("Helper heartbeat counter exhausted")?;
            self.control(local::ClientControl::Ping {
                lease_id,
                sequence: self.ping,
            })?;
            self.next_ping = Instant::now() + Duration::from_secs(local::HEARTBEAT_SECONDS);
        }
        for _ in 0..32 {
            if self.write.is_none() {
                let bytes = self
                    .controls_out
                    .pop_front()
                    .or_else(|| self.packets_out.pop_front());
                let Some(bytes) = bytes else {
                    break;
                };
                self.write = Some(WriteFrame {
                    bytes,
                    offset: 0,
                    deadline: None,
                });
            }
            let frame = self.write.as_mut().expect("owned write frame");
            let deadline = *frame
                .deadline
                .get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
            if Instant::now() >= deadline {
                return self.poison("Helper write deadline expired; delivery remains uncertain");
            }
            match self.socket.try_write(&frame.bytes[frame.offset..]) {
                Ok(0) => return self.poison("Helper socket write ended"),
                Ok(count) => {
                    frame.offset += count;
                    if frame.offset == frame.bytes.len() {
                        self.write = None;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    return self.poison("Helper socket write failed; delivery remains uncertain");
                }
            }
        }
        Ok(())
    }
    // Do not interpret closure/heartbeat identity until the preceding Offer is validated
    // by the owner. Stream coalescing is not evidence that a later frame is out of order.
    fn process_aux_controls(&mut self) -> Result<()> {
        let Some(expected) = self.lease else {
            return Ok(());
        };
        loop {
            match self.controls_in.front() {
                Some(
                    local::HelperControl::Pong { .. }
                    | local::HelperControl::Closed { .. }
                    | local::HelperControl::CleanupPending { .. },
                ) => {}
                _ => return Ok(()),
            }
            match self
                .controls_in
                .pop_front()
                .expect("matched auxiliary control")
            {
                local::HelperControl::Pong { lease_id, sequence } => {
                    if lease_id != expected || sequence <= self.last_pong || sequence > self.ping {
                        return self.poison("Helper heartbeat identity changed");
                    }
                    self.last_pong = sequence;
                }
                local::HelperControl::Closed { lease_id, outcome } => {
                    if lease_id != expected || !outcome.complete() {
                        return self.poison("Invalid helper closure receipt");
                    }
                    self.closed = Some(outcome);
                    self.forwarding = false;
                }
                local::HelperControl::CleanupPending { lease_id, outcome } => {
                    if lease_id != expected {
                        return self.poison("Helper cleanup identity changed");
                    }
                    self.pending = Some(outcome);
                    self.forwarding = false;
                }
                _ => unreachable!("matched auxiliary control"),
            }
        }
    }
    fn bind_validated_offer(&mut self, lease: local::LeaseId) -> Result<()> {
        if self.lease.is_some() {
            return Err("Helper offered a second lease".into());
        }
        self.lease = Some(lease);
        self.process_aux_controls()
    }
    fn ensure_setup_open(&self) -> Result<()> {
        if self.closing
            || self.closed.is_some()
            || self.pending.is_some()
            || self.fault.is_some()
            || self.eof
        {
            Err("Helper lease ended during setup".into())
        } else {
            Ok(())
        }
    }
    /// Heartbeats/partial-frame progress continue while a bounded Provider RPC is outstanding.
    /// Even after helper failure, await the original RPC outcome rather than silently replay it.
    async fn during<F: Future>(&mut self, future: F) -> F::Output {
        tokio::pin!(future);
        loop {
            let _ = self.poll_io();
            tokio::select! {
                result = &mut future => return result,
                _ = tokio::time::sleep(Duration::from_millis(5)) => {},
            }
        }
    }
    async fn next_control(
        &mut self,
        deadline: Instant,
        stop: &watch::Receiver<bool>,
    ) -> Result<local::HelperControl> {
        loop {
            if *stop.borrow() {
                return Err("VPN start cancelled".into());
            }
            self.poll_io()?;
            if let Some(control) = self.controls_in.pop_front() {
                self.process_aux_controls()?;
                return Ok(control);
            }
            if self.closed.is_some() || self.pending.is_some() || self.eof {
                return Err("Helper closed during setup".into());
            }
            if Instant::now() >= deadline {
                return Err("Helper setup did not complete before its deadline".into());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    fn begin_close(&mut self) -> Result<()> {
        if self.closing {
            return Ok(());
        }
        self.closing = true;
        self.forwarding = false;
        self.controls_out.clear();
        self.packets_out.clear();
        self.packets_in.clear();
        if self.write.as_ref().is_some_and(|frame| frame.offset == 0) {
            self.write = None;
        }
        if self.closed.is_some() {
            return Ok(());
        }
        // Preserve an already-started packet's offset; complete it before the Close frame.
        if let Some(lease_id) = self.lease {
            self.control(local::ClientControl::Close { lease_id })
        } else {
            let _ = self.shutdown.shutdown(Shutdown::Both);
            Ok(())
        }
    }
}

struct Cleanup {
    client: Arc<Client>,
    session_id: String,
    acceptance_dispatched: bool,
    session_confirmed: bool,
    activation_dispatched: bool,
    child: Option<HelperChild>,
    channel: Option<HelperChannel>,
    packet_io: Option<HostPacketIo>,
    packet_admission: Option<IncomingVpnPacketAdmission>,
    closed_receipt: Option<local::CleanupOutcome>,
    child_exit: Option<Option<i32>>,
    audit_confirmed: bool,
}
async fn worker(
    request: HelperExitRequest,
    stop: watch::Receiver<bool>,
    mut retries: mpsc::Receiver<()>,
    progress: watch::Sender<HelperExitPhase>,
) -> HelperExitOutcome {
    let mut cleanup = Cleanup {
        client: Arc::clone(&request.client),
        session_id: request.session.id.clone(),
        acceptance_dispatched: false,
        activation_dispatched: false,
        session_confirmed: true,
        child: None,
        channel: None,
        packet_io: None,
        packet_admission: None,
        closed_receipt: None,
        child_exit: None,
        audit_confirmed: false,
    };
    let mut drops = 0u64;
    let mut terminal_error =
        setup_and_forward(&request, &stop, &progress, &mut cleanup, &mut drops)
            .await
            .err();
    progress.send_replace(HelperExitPhase::Closing);
    if let Some(channel) = cleanup.channel.as_mut() {
        let _ = channel.begin_close();
    }
    // Helper stop is already requested. Retain both exact I/O owners while closing
    // the binary consumer; its ACK is never substituted for helper/session cleanup.
    if let Some(packet_io) = cleanup.packet_io.as_mut() {
        let result = match cleanup.channel.as_mut() {
            Some(channel) => channel.during(packet_io.close()).await,
            None => packet_io.close().await,
        };
        let receipt = serde_json::json!({"version":1,"consumer_ack_and_eof":result.is_ok(),"error":result.as_ref().err()});
        if let Err(error) = durable_new(
            &request.audit_directory.join("packet-lane-close.json"),
            &receipt,
        ) {
            retain_error(&mut terminal_error, error);
        }
        if let Err(error) = result {
            retain_error(&mut terminal_error, error);
        }
        cleanup.packet_io.take();
    }
    if let Some(admission) = cleanup.packet_admission.as_ref() {
        let revoke = cleanup.client.revoke_incoming_vpn_packet_grant(admission);
        let result = match cleanup.channel.as_mut() {
            Some(channel) => channel.during(revoke).await,
            None => revoke.await,
        };
        if let Err(error) = result {
            retain_error(&mut terminal_error, error.to_string());
        }
    }
    close_provider(&mut cleanup).await;
    let mut retry_due = false;
    let mut receipt_attempted = false;
    loop {
        if let Some(channel) = cleanup.channel.as_mut() {
            let _ = channel.poll_io();
            if let Some(receipt) = channel.closed.clone() {
                cleanup.closed_receipt = Some(receipt);
            }
        }
        // Probe child through its retained exact owner, never infer exit from /proc absence.
        if let Some(child) = cleanup.child.as_mut()
            && cleanup.child_exit.is_none()
        {
            match child.wait_until_exit(Instant::now()).await {
                Ok(ChildCompletion::Exited(status)) => cleanup.child_exit = Some(status.code()),
                Ok(ChildCompletion::Pending { .. }) | Err(_) => {}
            }
        }
        let helper_confirmed = cleanup
            .closed_receipt
            .as_ref()
            .is_some_and(local::CleanupOutcome::complete);
        let no_helper_started = cleanup.child.is_none();
        let network_never_activated =
            !cleanup.activation_dispatched && cleanup.child_exit.is_some();
        let local_done = helper_confirmed || no_helper_started || network_never_activated;
        let outcome = HelperExitOutcome {
            session_id: cleanup.session_id.clone(),
            terminal_error: terminal_error.clone(),
            session_cleanup_confirmed: cleanup.session_confirmed,
            helper_started: cleanup.child.is_some(),
            network_never_activated,
            helper_closed_receipt: cleanup.closed_receipt.clone(),
            helper_exit_code: cleanup.child_exit.flatten(),
            child_wait_observed: cleanup.child_exit.is_some(),
            audit_confirmed: cleanup.audit_confirmed,
            denied_packets: drops,
        };
        if cleanup.session_confirmed
            && (no_helper_started || cleanup.child_exit.is_some())
            && (!receipt_attempted || retry_due)
        {
            let mut outcome = outcome;
            // Receipt stores the confirmed intended value only if the write and directory sync succeed.
            outcome.audit_confirmed = true;
            cleanup.audit_confirmed = append_receipt(&request.audit_directory, &outcome).is_ok();
            receipt_attempted = true;
            if cleanup.audit_confirmed {
                progress.send_replace(HelperExitPhase::Finished);
                return outcome;
            }
        }
        if retry_due {
            close_provider(&mut cleanup).await;
            if let Some(channel) = cleanup.channel.as_mut()
                && channel.pending.take().is_some()
                && channel.closed.is_none()
                && !channel.eof
                && channel.fault.is_none()
                && let Some(lease_id) = channel.lease
            {
                let _ = channel.control(local::ClientControl::RetryCleanup { lease_id });
            }
            retry_due = false;
        }
        progress.send_replace(if helper_confirmed && cleanup.session_confirmed {
            HelperExitPhase::WaitingForChild
        } else {
            HelperExitPhase::CleanupPending {
                session_confirmed: cleanup.session_confirmed,
                helper_confirmed: local_done,
                audit_confirmed: cleanup.audit_confirmed,
            }
        });
        tokio::select! {
            retry = retries.recv() => { if retry.is_some() { retry_due = true; } else { tokio::time::sleep(Duration::from_millis(20)).await; } },
            _ = tokio::time::sleep(Duration::from_millis(5)) => {},
        }
    }
}
async fn close_provider(cleanup: &mut Cleanup) {
    if !cleanup.acceptance_dispatched {
        cleanup.session_confirmed = true;
        return;
    }
    if cleanup.session_confirmed {
        return;
    }
    let close = cleanup.client.close_session(&cleanup.session_id);
    cleanup.session_confirmed = match cleanup.channel.as_mut() {
        Some(channel) => channel.during(close).await.is_ok(),
        None => close.await.is_ok(),
    };
}

async fn setup_and_forward(
    request: &HelperExitRequest,
    stop: &watch::Receiver<bool>,
    progress: &watch::Sender<HelperExitPhase>,
    cleanup: &mut Cleanup,
    drops: &mut u64,
) -> Result<()> {
    check_stop(stop)?;
    let pinned = request
        .client
        .pin_provider_generation()
        .await
        .map_err(|e| e.to_string())?;
    if !request.client.shares_pinned_provider_generation(&pinned) {
        return Err("Pin the Provider before VPN approval".into());
    }
    check_owner(request).await?;
    if request
        .client
        .session_peer(&request.session.id)
        .await
        .map_err(|e| e.to_string())?
        != request.peer
    {
        return Err("The approved VPN peer changed".into());
    }
    check_stop(stop)?;
    let access = match request.grant.destination_policy {
        ExitDestinationPolicy::InternetOnly => local::Access::InternetOnly,
        ExitDestinationPolicy::InternetAndPrivateNetworks => {
            local::Access::InternetAndPrivateNetworks
        }
    };
    let lifetime = request
        .grant
        .expires_at_unix_seconds
        .checked_sub(now()?)
        .ok_or("VPN approval expired")?;
    let lifetime =
        u32::try_from(lifetime).map_err(|_| "VPN approval exceeds the helper lifetime bound")?;
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| "Cannot allocate VPN request nonce")?;
    let open = request.local_open(nonce, access, lifetime);
    open.validate(access, local::MAX_LEASE_SECONDS)
        .map_err(|e| e.to_string())?;
    let expected_uid = rustix::process::getuid().as_raw();
    if expected_uid == 0 || rustix::process::geteuid().as_raw() != expected_uid {
        return Err("The Centeral GUI must remain unprivileged".into());
    }
    // Retain failure inside the frontend owner instead of abandoning a new approval directory.
    std::fs::File::open(
        request
            .audit_directory
            .parent()
            .ok_or("VPN audit has no parent")?,
    )
    .and_then(|f| f.sync_all())
    .map_err(|e| e.to_string())?;
    // Public identity only: no bearer token or credential digest enters the audit.
    let provider_identity = request
        .client
        .underlay_provider_identity()
        .await
        .map_err(|e| e.to_string())?;
    if provider_identity.account_id != request.owner_account {
        return Err("Original Provider account changed before approval persistence".into());
    }
    check_stop(stop)?;
    durable_new(
        &request.audit_directory.join("helper-approval.json"),
        &serde_json::json!({
            "version":2, "owner_account":request.owner_account, "session_id":request.session.id,
            "provider_identity":provider_identity,
            "peer":request.peer, "grant":request.grant, "helper_access":access
        }),
    )?;
    progress.send_replace(HelperExitPhase::AwaitingSystemAuthorization);
    cleanup.child = Some(launch_with_ordinary_consent(access).map_err(|e| e.to_string())?);
    let socket = cleanup
        .child
        .as_mut()
        .expect("owned helper child")
        .take_transport()
        .map_err(|e| e.to_string())?;
    cleanup.channel = Some(
        HelperChannel::new(socket, stop.clone(), request.grant.expires_at_unix_seconds)
            .map_err(|e| e.to_string())?,
    );
    let channel = cleanup.channel.as_mut().expect("owned helper channel");
    durable_new(
        &request.audit_directory.join("helper-open-intent.json"),
        &open,
    )?;
    channel.control(local::ClientControl::Open(open.clone()))?;
    let offer = match channel
        .next_control(Instant::now() + Duration::from_secs(120), stop)
        .await?
    {
        local::HelperControl::Offer(offer) => offer,
        local::HelperControl::Failed { code } => {
            return Err(format!(
                "Installed VPN helper could not reserve a network ({code:?})"
            ));
        }
        _ => return Err("Unexpected helper setup response".into()),
    };
    progress.send_replace(HelperExitPhase::Reserving);
    offer
        .validate(&open, expected_uid)
        .map_err(|e| e.to_string())?;
    channel.bind_validated_offer(offer.lease_id)?;
    channel.ensure_setup_open()?;
    let network = offer.exit_network();
    let mut prospective = request.session.clone();
    prospective.status = SessionStatus::Open;
    AdmittedVpnSession::admit(
        request.client.app_id(),
        &prospective,
        &request.peer,
        request.grant.clone(),
        network.clone(),
        now()?,
    )
    .map_err(|e| e.to_string())?;
    durable_new(&request.audit_directory.join("helper-offer.json"), &offer)?;
    check_stop(stop)?;
    channel.during(check_owner(request)).await?;
    let current_peer = channel
        .during(request.client.session_peer(&request.session.id))
        .await
        .map_err(|e| e.to_string())?;
    if current_peer != request.peer {
        return Err("The approved VPN peer changed before acceptance".into());
    }
    check_stop(stop)?;
    channel.ensure_setup_open()?;
    progress.send_replace(HelperExitPhase::Accepting);
    durable_new(
        &request.audit_directory.join("provider-accept-intent.json"),
        &serde_json::json!({"session_id": request.session.id}),
    )?;
    cleanup.acceptance_dispatched = true;
    cleanup.session_confirmed = false;
    channel
        .during(request.client.accept_session(&request.session.id))
        .await
        .map_err(|e| e.to_string())?;
    channel.during(check_owner(request)).await?;
    let current_peer = channel
        .during(request.client.session_peer(&request.session.id))
        .await
        .map_err(|e| e.to_string())?;
    if current_peer != request.peer {
        return Err("The approved VPN peer changed after acceptance".into());
    }
    let mut admission = AdmittedVpnSession::admit(
        request.client.app_id(),
        &prospective,
        &current_peer,
        request.grant.clone(),
        network.clone(),
        now()?,
    )
    .map_err(|e| e.to_string())?;
    check_stop(stop)?;
    let packet_approval = IncomingVpnPacketApproval {
        account_public_key: request.owner_account.clone(),
        session_id: request.session.id.clone(),
        peer: current_peer.clone(),
        grant: request.grant.clone(),
        network: network.clone(),
    };
    durable_new(
        &request.audit_directory.join("packet-admission-intent.json"),
        &packet_approval,
    )?;
    let packet_admission = channel
        .during(register_original(&request.client, packet_approval))
        .await?;
    cleanup.packet_admission = Some(packet_admission.clone());
    check_stop(stop)?;
    progress.send_replace(HelperExitPhase::Activating);
    durable_new(
        &request.audit_directory.join("helper-activate-intent.json"),
        &serde_json::json!({"lease_id": offer.lease_id}),
    )?;
    channel.control(local::ClientControl::Activate {
        lease_id: offer.lease_id,
    })?;
    cleanup.activation_dispatched = true;
    match channel
        .next_control(Instant::now() + Duration::from_secs(30), stop)
        .await?
    {
        local::HelperControl::Ready { lease_id } if lease_id == offer.lease_id => {}
        _ => return Err("Helper did not confirm the exact activated lease".into()),
    }
    progress.send_replace(HelperExitPhase::Negotiating);
    let mut handshake = HostNegotiation::new(network, request.grant.destination_policy)
        .map_err(|e| e.to_string())?;
    let handshake_deadline = Instant::now() + Duration::from_secs(20);
    let mut sequence = 0;
    let mut next_owner_check = Instant::now();
    'handshake: loop {
        check_stop(stop)?;
        admission.check_active(now()?).map_err(|e| e.to_string())?;
        channel.poll_io()?;
        ensure_active_channel(channel)?;
        if Instant::now() >= next_owner_check {
            check_active_owner(request, channel, &admission).await?;
            next_owner_check = Instant::now() + Duration::from_secs(1);
        }
        let events = channel
            .during(request.client.poll_events(sequence, 256))
            .await
            .map_err(|e| e.to_string())?;
        for record in events {
            check_stop(stop)?;
            admission.check_active(now()?).map_err(|e| e.to_string())?;
            if channel.closing {
                return Err("Helper lease is closing".into());
            }
            if record.sequence <= sequence {
                return Err("VPN event sequence did not advance".into());
            }
            sequence = record.sequence;
            match record.event {
                Event::SessionChanged(session)
                    if session.id == request.session.id
                        && matches!(
                            session.status,
                            SessionStatus::Closed | SessionStatus::Rejected
                        ) =>
                {
                    return Err("Peer closed the VPN session".into());
                }
                Event::SessionDatagram {
                    session_id,
                    payload,
                } if session_id == request.session.id && payload.starts_with(b"CVPC\x01") => {
                    let reply = handshake
                        .handle(Control::decode(&payload).map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())?;
                    let rejected = matches!(&reply, Control::Rejected { .. });
                    channel
                        .during(request.client.session_send_datagram(
                            &session_id,
                            reply.encode().map_err(|e| e.to_string())?,
                        ))
                        .await
                        .map_err(|e| e.to_string())?;
                    if rejected {
                        return Err(
                            "Peer VPN request exceeds original approved configuration".into()
                        );
                    }
                    if handshake.established() {
                        admission
                            .restrict_to(handshake.selected_access().map_err(|e| e.to_string())?)
                            .map_err(|e| e.to_string())?;
                        // Stop at this exact consumed Ready cursor. Later records from this
                        // non-destructive poll are consumed only by the new binary reader.
                        break 'handshake;
                    }
                }
                _ => {}
            }
        }
        if Instant::now() >= handshake_deadline {
            return Err("Peer did not finish VPN negotiation".into());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    check_stop(stop)?;
    ensure_active_channel(channel)?;
    cleanup.packet_io = Some(
        channel
            .during(HostPacketIo::connect(
                &request.client,
                packet_admission,
                handshake
                    .established_nonce()
                    .map_err(|e| e.to_string())?
                    .to_owned(),
                handshake.selected_access().map_err(|e| e.to_string())?,
                sequence,
            ))
            .await?,
    );
    channel.forwarding = true;
    progress.send_replace(HelperExitPhase::Forwarding);
    let packet_io = cleanup
        .packet_io
        .as_mut()
        .ok_or("Host packet owner missing after attach")?;
    loop {
        check_stop(stop)?;
        admission.check_active(now()?).map_err(|e| e.to_string())?;
        channel.poll_io()?;
        ensure_active_channel(channel)?;
        if Instant::now() >= next_owner_check {
            check_active_owner(request, channel, &admission).await?;
            next_owner_check = Instant::now() + Duration::from_secs(1);
        }
        let mut outgoing = Vec::with_capacity(MAX_PACKETS);
        for _ in 0..MAX_PACKETS {
            let Some(packet) = channel.packets_in.pop_front() else {
                break;
            };
            match admission.encode(&packet, PacketDirection::ToClient, now()?) {
                Ok(frame) => outgoing.push(frame),
                Err(VpnError::Permission) => *drops = drops.saturating_add(1),
                Err(error) => return Err(error.to_string()),
            }
        }
        // One owned exchange remains alive through Stop and helper heartbeats. No
        // JSON packet send/poll reader remains after the exact cursor handoff.
        let incoming = channel.during(packet_io.exchange(outgoing)).await?;
        check_stop(stop)?;
        admission.check_active(now()?).map_err(|e| e.to_string())?;
        ensure_active_channel(channel)?;
        for frame in incoming {
            match admission.decode(
                &request.session.id,
                &frame,
                PacketDirection::FromClient,
                now()?,
            ) {
                Ok(packet) => {
                    if !channel.packet(packet.to_vec())? {
                        *drops = drops.saturating_add(1);
                    }
                }
                Err(VpnError::Permission) => *drops = drops.saturating_add(1),
                Err(error) => return Err(error.to_string()),
            }
        }
    }
}
fn retain_error(original: &mut Option<String>, error: String) {
    if let Some(original) = original {
        original.push_str("; ");
        original.push_str(&error);
    } else {
        *original = Some(error);
    }
}
fn ensure_active_channel(channel: &HelperChannel) -> Result<()> {
    if channel.closed.is_some()
        || channel.pending.is_some()
        || channel.eof
        || channel.closing
        || channel.fault.is_some()
    {
        return Err("Helper stopped the active lease".into());
    }
    if !channel.controls_in.is_empty() {
        return Err("Helper sent an unexpected active-session control".into());
    }
    Ok(())
}
async fn check_active_owner(
    request: &HelperExitRequest,
    channel: &mut HelperChannel,
    admission: &AdmittedVpnSession,
) -> Result<()> {
    channel.during(check_owner(request)).await?;
    let peer = channel
        .during(request.client.session_peer(&request.session.id))
        .await
        .map_err(|e| e.to_string())?;
    if peer.initiated_by_local || !admission.matches_peer(&peer) {
        return Err("VPN authenticated incoming peer changed".into());
    }
    Ok(())
}

async fn check_owner(request: &HelperExitRequest) -> Result<()> {
    let (account, _) = request.client.identity().await.map_err(|e| e.to_string())?;
    if account != request.owner_account {
        return Err("Original VPN Provider account changed".into());
    }
    Ok(())
}
fn check_stop(stop: &watch::Receiver<bool>) -> Result<()> {
    if *stop.borrow() {
        Err("VPN operation stopped".into())
    } else {
        Ok(())
    }
}
fn now() -> Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|t| t.as_secs())
        .map_err(|_| "System clock precedes epoch".into())
}
fn durable_new(path: &Path, value: &impl Serialize) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| e.to_string())?;
    file.write_all(&bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| e.to_string())?;
    std::fs::File::open(path.parent().ok_or("VPN audit has no parent")?)
        .and_then(|f| f.sync_all())
        .map_err(|e| e.to_string())
}
fn append_receipt(directory: &Path, outcome: &HelperExitOutcome) -> Result<()> {
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).map_err(|_| "Cannot allocate cleanup receipt")?;
    let id: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    durable_new(
        &directory.join(format!("helper-outcome-{id}.json")),
        outcome,
    )?;
    std::fs::File::open(directory.parent().ok_or("VPN audit has no parent")?)
        .and_then(|f| f.sync_all())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
impl HelperExitControl {
    pub(crate) fn host_lifecycle_fixture(
        stop: watch::Sender<bool>,
        retry: mpsc::Sender<()>,
        progress: watch::Receiver<HelperExitPhase>,
    ) -> Self {
        Self {
            stop,
            retry,
            progress,
        }
    }
}

#[cfg(test)]
include!("helper-client-tests.rs");
