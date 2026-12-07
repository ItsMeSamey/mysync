//! Private helper client-role dispatcher. No route or runtime-ready authority is fabricated here.
#![forbid(unsafe_code)]

use crate::client_helper_protocol::{ControlSender, FrameReceiver, ReceivedFrame};
use crate::helper_packet_pump::{
    HelperPacketOwner, PacketReadiness, PrePacketReporter, UnstartedPacketTransport,
};
use crate::helper_socket_registry::{Purpose, Receipt, SocketRegistry};
use crate::route_executor::PolicyPhase;
use crate::route_executor::allocation::{
    ClientNetworkAllocation, ClientReservation, OwnedClientLink, OwnedClientLinkRegistration,
    PolicyOfferPermit, ReleasedClientAllocation,
};
use crate::underlay_wire::{
    Accepted, AllocatedPolicy, ControlPacket, DescriptorMetadata, DescriptorState, HandoffTicket,
    Hello, LeaseBinding, SocketIdentity, SocketKind, SocketPurpose,
};
use centeral_sdk::vpn::{ClientConfiguration, ExitDestinationPolicy};
use rustix::net::{AddressFamily, SocketType, sockopt};
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, SockRef, Type};
use std::collections::BTreeMap;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientAccess {
    InternetOnly,
    InternetAndPrivateNetworks,
}
impl ClientAccess {
    pub fn argument(self) -> &'static str {
        match self {
            Self::InternetOnly => "--client-internet-stdio-v1",
            Self::InternetAndPrivateNetworks => "--client-private-networks-stdio-v1",
        }
    }
    fn from_argument(value: &str) -> io::Result<Self> {
        match value {
            "--client-internet-stdio-v1" => Ok(Self::InternetOnly),
            "--client-private-networks-stdio-v1" => Ok(Self::InternetAndPrivateNetworks),
            _ => Err(invalid("Unknown client helper role")),
        }
    }
}

/// Transported only over the verified inherited private GUI socket. Never log or persist its ticket.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientBootstrap {
    pub binding: LeaseBinding,
    pub ticket: HandoffTicket,
    pub provider_listener: PathBuf,
    pub provider_uid: u32,
    pub provider_pid: u32,
    pub access: ClientAccess,
    pub configuration: ClientConfiguration,
}

/// This proves the inherited caller UID, not the post-exec helper identity. Provider separately
/// authenticates the helper's outbound connection with fresh kernel credentials.
pub struct VerifiedInvocation {
    invoking_uid: u32,
    gui_pid: u32,
    access: ClientAccess,
    pub(crate) gui: UnixStream,
}
impl VerifiedInvocation {
    pub fn take_inherited() -> io::Result<Self> {
        let args: Vec<_> = std::env::args_os().take(4).collect();
        if args.len() != 2
            || rustix::process::getuid().as_raw() != 0
            || rustix::process::geteuid().as_raw() != 0
        {
            return Err(invalid("Invalid helper invocation"));
        }
        let access =
            ClientAccess::from_argument(args[1].to_str().ok_or_else(|| invalid("Invalid role"))?)?;
        let value = std::env::var("PKEXEC_UID").map_err(|_| invalid("Missing invoking UID"))?;
        if value.is_empty() || value.len() > 10 || !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid("Invalid invoking UID"));
        }
        let invoking_uid = value
            .parse::<u32>()
            .map_err(|_| invalid("Invalid invoking UID"))?;
        let input = std::io::stdin();
        let output = std::io::stdout();
        for socket in [
            &input as &dyn std::os::fd::AsFd,
            &output as &dyn std::os::fd::AsFd,
        ] {
            if sockopt::socket_type(socket.as_fd())? != SocketType::STREAM
                || sockopt::socket_domain(socket.as_fd())? != AddressFamily::UNIX
            {
                return Err(invalid("Inherited channel is not a Unix stream"));
            }
        }
        let first = rustix::fs::fstat(&input)?;
        let second = rustix::fs::fstat(&output)?;
        let peer = sockopt::socket_peercred(&input)?;
        if invoking_uid == 0
            || peer.uid.as_raw() != invoking_uid
            || peer.pid.as_raw_nonzero().get() <= 0
            || first.st_dev != second.st_dev
            || first.st_ino != second.st_ino
        {
            return Err(invalid(
                "Inherited channel does not match its invoking user",
            ));
        }
        let gui = UnixStream::from(rustix::io::fcntl_dupfd_cloexec(&input, 3)?);
        gui.set_nonblocking(true)?;
        Ok(Self {
            invoking_uid,
            gui_pid: peer.pid.as_raw_nonzero().get() as u32,
            access,
            gui,
        })
    }
    pub fn invoking_uid(&self) -> u32 {
        self.invoking_uid
    }
    pub fn gui_pid(&self) -> u32 {
        self.gui_pid
    }
    /// The same receiver must be retained until the one bootstrap frame completes.
    pub fn try_read_bootstrap(&self, reader: &mut FrameReceiver) -> io::Result<bool> {
        reader.try_progress(&self.gui)
    }
    fn validate_bootstrap(&self, value: &ClientBootstrap) -> io::Result<()> {
        let expected_access = match self.access {
            ClientAccess::InternetOnly => ExitDestinationPolicy::InternetOnly,
            ClientAccess::InternetAndPrivateNetworks => {
                ExitDestinationPolicy::InternetAndPrivateNetworks
            }
        };
        if !value.binding.is_valid()
            || value.provider_uid != self.invoking_uid
            || value.provider_pid == 0
            || value.access != self.access
            || value.configuration.access != expected_access
            || value
                .configuration
                .digest()
                .map_err(|_| invalid("Invalid negotiated VPN configuration"))?
                != value.binding.config_digest
            || !value.provider_listener.is_absolute()
        {
            return Err(invalid("Bootstrap binding does not match ordinary consent"));
        }
        let metadata = std::fs::symlink_metadata(&value.provider_listener)?;
        let parent = value
            .provider_listener
            .parent()
            .ok_or_else(|| invalid("Missing listener parent"))?;
        let parent_metadata = std::fs::symlink_metadata(parent)?;
        if !metadata.file_type().is_socket()
            || metadata.uid() != self.invoking_uid
            || metadata.permissions().mode() & 0o777 != 0o600
            || !parent_metadata.is_dir()
            || parent_metadata.file_type().is_symlink()
            || parent_metadata.uid() != self.invoking_uid
            || parent_metadata.permissions().mode() & 0o777 != 0o700
        {
            return Err(invalid(
                "Provider listener is not private to the invoking user",
            ));
        }
        // Path races cannot substitute a root/foreign service: kernel peer UID/PID are checked after
        // connect and before the ticket is sent. There is no cross-UID /proc or privileged fallback.
        Ok(())
    }
    fn validate_packet_channel(&self, descriptor: OwnedFd) -> io::Result<UnstartedPacketTransport> {
        let stat = rustix::fs::fstat(&descriptor)?;
        let peer = sockopt::socket_peercred(&descriptor)?;
        if sockopt::socket_type(&descriptor)? != SocketType::STREAM
            || sockopt::socket_domain(&descriptor)? != AddressFamily::UNIX
            || stat.st_uid != self.invoking_uid
            || peer.uid.as_raw() != self.invoking_uid
            || peer.pid.as_raw_nonzero().get() as u32 != self.gui_pid
        {
            return Err(invalid(
                "Packet endpoint does not belong to the original GUI owner",
            ));
        }
        let stream = UnixStream::from(descriptor);
        stream.set_nonblocking(true)?;
        Ok(UnstartedPacketTransport::from_authenticated_bootstrap(
            stream,
        ))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeState {
    Waiting,
    Ready {
        binding: Box<LeaseBinding>,
        policy: AllocatedPolicy,
        revision: u64,
    },
    Revoked,
}

/// Created only after the outbound helper connection's kernel Provider identity and Accepted match.
#[derive(Clone)]
pub struct AuthenticatedAttachment {
    binding: LeaseBinding,
    uid: u32,
    provider_pid: u32,
    access: ClientAccess,
    alive: watch::Receiver<bool>,
}
impl AuthenticatedAttachment {
    pub fn binding(&self) -> &LeaseBinding {
        &self.binding
    }
    pub fn invoking_uid(&self) -> u32 {
        self.uid
    }
    pub fn provider_pid(&self) -> u32 {
        self.provider_pid
    }
    pub fn access(&self) -> ClientAccess {
        self.access
    }
    pub fn validate_current(&self) -> io::Result<()> {
        if !*self.alive.borrow() || self.alive.has_changed().is_err() {
            Err(invalid("Original Provider attachment has ended"))
        } else {
            Ok(())
        }
    }
}

/// Evidence of an authenticated Provider runtime lease, separate from packet or routing readiness.
#[derive(Clone)]
pub struct AuthenticatedUnderlayEvidence {
    attachment: AuthenticatedAttachment,
    allocation_id: [u8; 16],
    policy: AllocatedPolicy,
    initial_revision: u64,
    runtime: watch::Receiver<RuntimeState>,
}

/// Historical exact completion, not a live coverage authority. Normal channel closure cannot
/// invalidate already observed cleanup. The allocator consumes this evidence for the same lease.
pub struct AuthenticatedUnderlayRelease {
    binding: LeaseBinding,
    allocation_id: [u8; 16],
    policy: AllocatedPolicy,
}
impl AuthenticatedUnderlayRelease {
    pub fn binding(&self) -> &LeaseBinding {
        &self.binding
    }
    pub fn allocation_id(&self) -> [u8; 16] {
        self.allocation_id
    }
    pub fn policy(&self) -> &AllocatedPolicy {
        &self.policy
    }
    pub fn validate_current(&self) -> io::Result<()> {
        if self.binding.is_valid()
            && self.policy.transport_mark != 0
            && self.policy.route_table != 0
            && self.policy.rule_priority != 0
        {
            Ok(())
        } else {
            Err(invalid("Completed underlay release binding is invalid"))
        }
    }
}
impl AuthenticatedUnderlayEvidence {
    pub fn binding(&self) -> &LeaseBinding {
        self.attachment.binding()
    }
    pub fn invoking_uid(&self) -> u32 {
        self.attachment.invoking_uid()
    }
    pub fn allocation_id(&self) -> [u8; 16] {
        self.allocation_id
    }
    pub fn policy(&self) -> &AllocatedPolicy {
        &self.policy
    }
    pub fn coverage_revision(&self) -> u64 {
        self.initial_revision
    }
    pub fn runtime_watch(&self) -> watch::Receiver<RuntimeState> {
        self.runtime.clone()
    }
    pub fn validate_current(&self) -> io::Result<()> {
        self.attachment.validate_current()?;
        if self.runtime.has_changed().is_err() {
            return Err(invalid("Runtime authority ended"));
        }
        match &*self.runtime.borrow() {
            RuntimeState::Ready {
                binding,
                policy,
                revision,
            } if binding.as_ref() == self.binding()
                && policy == &self.policy
                && *revision >= self.initial_revision =>
            {
                Ok(())
            }
            _ => Err(invalid("Original runtime coverage is not ready")),
        }
    }
}

/// Retains the single connect task and every partial Hello/Accepted byte. Cancellation of a wait
/// never launches a second connection or resends a consumed ticket.
#[must_use]
pub struct AttachmentAttempt {
    invocation: Option<VerifiedInvocation>,
    bootstrap: ClientBootstrap,
    connecting: Option<JoinHandle<io::Result<UnixStream>>>,
    stream: Option<UnixStream>,
    hello: ControlSender,
    reader: FrameReceiver,
    deadline: Instant,
    failed: bool,
    packet_stream: Option<UnstartedPacketTransport>,
}
impl AttachmentAttempt {
    pub fn start(
        invocation: VerifiedInvocation,
        bootstrap: ClientBootstrap,
        packet_channel: OwnedFd,
    ) -> io::Result<Self> {
        invocation.validate_bootstrap(&bootstrap)?;
        let packet_stream = invocation.validate_packet_channel(packet_channel)?;
        let path = bootstrap.provider_listener.clone();
        let uid = bootstrap.provider_uid;
        let pid = bootstrap.provider_pid;
        let hello = ControlSender::new(&ControlPacket::Hello(Hello {
            binding: bootstrap.binding.clone(),
            ticket: bootstrap.ticket.clone(),
        }))?;
        let connecting = tokio::spawn(async move {
            let socket = tokio::net::UnixStream::connect(path).await?;
            let peer = sockopt::socket_peercred(&socket)?;
            if peer.uid.as_raw() != uid || peer.pid.as_raw_nonzero().get() as u32 != pid {
                return Err(invalid("Connected Provider kernel identity changed"));
            }
            socket.into_std()
        });
        Ok(Self {
            invocation: Some(invocation),
            bootstrap,
            connecting: Some(connecting),
            stream: None,
            hello,
            reader: FrameReceiver::default(),
            deadline: Instant::now() + Duration::from_secs(30),
            failed: false,
            packet_stream: Some(packet_stream),
        })
    }
    pub async fn wait_connected(&mut self) -> io::Result<()> {
        if self.failed {
            return Err(invalid("Attachment attempt failed"));
        }
        if let Some(task) = self.connecting.as_mut() {
            // JoinHandle remains stored if this wait is canceled.
            let joined = task.await;
            self.connecting.take();
            let result = match joined {
                Ok(result) => result,
                Err(_) => {
                    self.failed = true;
                    return Err(invalid("Provider connect worker failed"));
                }
            };
            match result {
                Ok(stream) => self.stream = Some(stream),
                Err(error) => {
                    self.failed = true;
                    return Err(error);
                }
            }
        }
        Ok(())
    }
    pub fn try_handshake(&mut self) -> io::Result<bool> {
        if self.failed || Instant::now() >= self.deadline {
            self.failed = true;
            return Err(invalid(
                "Attachment failed or expired; retain its original outcome",
            ));
        }
        let stream = self
            .stream
            .as_ref()
            .ok_or_else(|| invalid("Original connect has not joined"))?;
        if !self.hello.try_progress(stream)? {
            return Ok(false);
        }
        self.reader.try_progress(stream)
    }
    pub fn finish(&mut self) -> io::Result<HelperDispatcher> {
        if self.failed
            || self.connecting.is_some()
            || !self.reader.complete()
            || Instant::now() >= self.deadline
        {
            return Err(invalid("Attachment is not complete"));
        }
        let packet = std::mem::take(&mut self.reader).into_frame()?;
        if !matches!(packet, ReceivedFrame::Control(ControlPacket::Accepted(Accepted { binding }))
            if binding == self.bootstrap.binding)
        {
            return Err(invalid("Provider did not accept the exact attachment"));
        }
        let invocation = self
            .invocation
            .take()
            .ok_or_else(|| invalid("Invocation owner is absent"))?;
        let (alive_tx, alive) = watch::channel(true);
        let (runtime_tx, runtime) = watch::channel(RuntimeState::Waiting);
        let (registration_tx, registration_rx) = mpsc::channel(1);
        let attachment = AuthenticatedAttachment {
            binding: self.bootstrap.binding.clone(),
            uid: invocation.invoking_uid,
            provider_pid: self.bootstrap.provider_pid,
            access: invocation.access,
            alive,
        };
        Ok(HelperDispatcher {
            invocation,
            stream: self
                .stream
                .take()
                .ok_or_else(|| invalid("Provider channel is absent"))?,
            attachment,
            alive_tx,
            runtime_tx,
            runtime,
            reader: FrameReceiver::default(),
            reply: None,
            registry: None,
            policy: None,
            allocation_id: None,
            revision: 0,
            revoked: false,
            metadata: BTreeMap::new(),
            route: RouteOwnership::NeverDispatched,
            next_route_ticket: 1,
            route_cleanup_confirmed: false,
            gui_state: GuiState::Active,
            last_gui_heartbeat: Instant::now(),
            provider_released: false,
            release_evidence_taken: false,
            allocation_released: false,
            offer_permit: None,
            provider_closed_normally: false,
            disable_requested: false,
            suspension_confirmed: false,
            packet_stream: self.packet_stream.take(),
            configuration: self.bootstrap.configuration.clone(),
            health_notice_pending: false,
            packet_owner: None,
            packet_start_attempted: false,
            packet_joined: true,
            packet_failure: None,
            packet_readiness: None,
            packet_activation_published: false,
            released_receipt: None,
            pending_release_proof: None,
            final_ack_pending: false,
            preparation_close_pending: false,
            network_close_started: false,
            packet_reporter: None,
            registration_tx,
            registration_rx,
            registration: None,
            registration_dispatched: false,
            registration_settled: None,
        })
    }
    /// Ordinary connection closure. No signal or replacement attempt; join the original connect task.
    pub async fn close_and_join(&mut self) -> io::Result<()> {
        self.failed = true;
        if let Some(stream) = &self.stream {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        if let Some(task) = self.connecting.as_mut() {
            // Cancellation before attachment cannot have marked sockets. Abort this exact local
            // connect future, then join it; never signal pkexec, Provider or shared infrastructure.
            task.abort();
            let _ = task.await;
            self.connecting.take();
        }
        self.stream.take();
        Ok(())
    }
}

/// No serialized cleanup boolean can construct or advance this state.
enum RouteOwnership {
    NeverDispatched,
    PreparationClosedWithoutAllocation,
    Intent {
        ticket: u64,
    },
    Owned {
        ticket: u64,
        allocation: ClientNetworkAllocation,
    },
}
pub struct RouteInstallTicket {
    sequence: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuiState {
    Active,
    DisableRequested,
    Lost,
}

#[must_use = "retain registry, original channels and route owner through all cleanup"]
pub struct HelperDispatcher {
    invocation: VerifiedInvocation,
    stream: UnixStream,
    attachment: AuthenticatedAttachment,
    alive_tx: watch::Sender<bool>,
    runtime_tx: watch::Sender<RuntimeState>,
    runtime: watch::Receiver<RuntimeState>,
    reader: FrameReceiver,
    reply: Option<ControlSender>,
    registry: Option<SocketRegistry>,
    policy: Option<AllocatedPolicy>,
    allocation_id: Option<[u8; 16]>,
    revision: u64,
    revoked: bool,
    metadata: BTreeMap<u64, DescriptorMetadata>,
    route: RouteOwnership,
    next_route_ticket: u64,
    route_cleanup_confirmed: bool,
    gui_state: GuiState,
    last_gui_heartbeat: Instant,
    provider_released: bool,
    release_evidence_taken: bool,
    allocation_released: bool,
    offer_permit: Option<PolicyOfferPermit>,
    provider_closed_normally: bool,
    disable_requested: bool,
    suspension_confirmed: bool,
    packet_stream: Option<UnstartedPacketTransport>,
    configuration: ClientConfiguration,
    health_notice_pending: bool,
    packet_owner: Option<HelperPacketOwner>,
    packet_start_attempted: bool,
    packet_joined: bool,
    packet_failure: Option<String>,
    packet_readiness: Option<PacketReadiness>,
    packet_activation_published: bool,
    released_receipt: Option<ReleasedClientAllocation>,
    pending_release_proof: Option<AuthenticatedUnderlayRelease>,
    final_ack_pending: bool,
    preparation_close_pending: bool,
    network_close_started: bool,
    packet_reporter: Option<PrePacketReporter>,
    registration_tx: mpsc::Sender<OwnedClientLinkRegistration>,
    registration_rx: mpsc::Receiver<OwnedClientLinkRegistration>,
    registration: Option<OwnedClientLinkRegistration>,
    registration_dispatched: bool,
    registration_settled: Option<(OwnedClientLink, bool)>,
}
impl HelperDispatcher {
    pub fn attachment(&self) -> AuthenticatedAttachment {
        self.attachment.clone()
    }
    pub fn configuration(&self) -> &ClientConfiguration {
        &self.configuration
    }
    pub(crate) fn registration_sender(&self) -> mpsc::Sender<OwnedClientLinkRegistration> {
        self.registration_tx.clone()
    }
    fn observe_registration(&mut self) -> io::Result<()> {
        if self.registration.is_none() {
            match self.registration_rx.try_recv() {
                Ok(mut request) => {
                    if self.registration_settled.is_some()
                        || request.owned().binding != self.attachment.binding
                        || Some(&request.owned().policy) != self.policy.as_ref()
                        || request.owned().ifindex == 0
                        || request.owned().name.is_empty()
                    {
                        request.fail("Owned-link registration binding is invalid".into());
                        return Err(invalid("Owned-link registration binding is invalid"));
                    }
                    self.registration = Some(request);
                    self.registration_dispatched = false;
                }
                Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected) => {
                }
            }
        }
        if self.revoked || self.disable_requested {
            if let Some(request) = self.registration.as_mut() {
                request
                    .fail("Original helper lifetime ended during owned-link registration".into());
            }
            if !self.registration_dispatched {
                self.registration.take();
            }
        }
        Ok(())
    }
    fn settle_registration(&mut self, actual: OwnedClientLink, accepted: bool) -> io::Result<()> {
        if let Some((settled, was_accepted)) = &self.registration_settled {
            return if *settled == actual && *was_accepted == accepted {
                Ok(())
            } else {
                Err(invalid("Owned-link terminal acknowledgment changed"))
            };
        }
        let expected = self
            .registration
            .as_ref()
            .ok_or_else(|| invalid("No original owned-link registration is pending"))?;
        if !self.registration_dispatched || expected.owned() != &actual {
            return Err(invalid(
                "Owned-link acknowledgment does not match original dispatch",
            ));
        }
        let mut request = self
            .registration
            .take()
            .expect("checked original registration");
        if accepted {
            if let Err(failure) = request.acknowledge(actual.clone()) {
                self.registration = Some(*failure.value);
                return Err(invalid(
                    "Owned-link acknowledgment retained an unresolved original request",
                ));
            }
        } else {
            // Rejection is sent only after the Provider joins and rolls back this exact exclusion.
            request.fail("Provider rejected the original owned-link registration".into());
            drop(request);
        }
        self.registration_settled = Some((actual, accepted));
        Ok(())
    }
    fn take_packet_transport(&mut self) -> io::Result<UnstartedPacketTransport> {
        self.packet_stream
            .take()
            .ok_or_else(|| invalid("Original packet transport already handed out"))
    }
    pub fn gui_state(&self) -> GuiState {
        self.gui_state
    }
    pub fn explicit_disable_requested(&self) -> bool {
        self.disable_requested
    }
    pub fn is_revoked(&self) -> bool {
        self.revoked
    }
    pub(crate) fn local_failure(&mut self) {
        self.revoke();
        self.stop_packet_admission();
    }
    pub fn provider_release_observed(&self) -> bool {
        self.provider_released
    }
    pub fn policy_was_offered(&self) -> bool {
        self.offer_permit.is_some()
    }
    pub fn allocator_release_observed(&self) -> bool {
        self.allocation_released
    }
    /// Failure before a policy permit cannot have enabled routing or protected a descriptor.
    /// This is only the original live actor's local preparation cancellation, not a wire command.
    pub(crate) fn cancel_unoffered_preparation(&mut self) -> io::Result<()> {
        if self.offer_permit.is_some()
            || self.policy.is_some()
            || !self.metadata.is_empty()
            || self.packet_start_attempted
        {
            return Err(invalid(
                "Offered preparation requires ordinary explicit Stop",
            ));
        }
        self.disable_requested = true;
        self.revoke_from_provider();
        Ok(())
    }
    pub fn packet_failure(&self) -> Option<&str> {
        self.packet_failure.as_deref()
    }
    pub fn packet_join_needed(&self) -> bool {
        !self.packet_joined
            && self
                .packet_owner
                .as_ref()
                .is_some_and(HelperPacketOwner::is_finished)
    }
    pub fn suspension_needed(&self) -> bool {
        self.revoked && !self.disable_requested && !self.suspension_confirmed
    }
    pub fn is_closed_normally(&self) -> bool {
        self.provider_closed_normally
            && self.registry_quiescent()
            && (matches!(
                self.route,
                RouteOwnership::PreparationClosedWithoutAllocation
            ) || (self.allocation_released && self.route_cleanup_confirmed))
    }
    pub fn original_route_ticket(&self) -> Option<u64> {
        match &self.route {
            RouteOwnership::Intent { ticket } | RouteOwnership::Owned { ticket, .. } => {
                Some(*ticket)
            }
            RouteOwnership::NeverDispatched
            | RouteOwnership::PreparationClosedWithoutAllocation => None,
        }
    }
    fn observe_gui(&mut self) -> io::Result<()> {
        if self.gui_state != GuiState::Active {
            return Ok(());
        }
        use rustix::net::{RecvAncillaryBuffer, RecvFlags, ReturnFlags, recvmsg};
        let mut byte = [0u8; 1];
        let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut ancillary = RecvAncillaryBuffer::new(&mut space);
        let result = recvmsg(
            &self.invocation.gui,
            &mut [std::io::IoSliceMut::new(&mut byte)],
            &mut ancillary,
            RecvFlags::DONTWAIT | RecvFlags::CMSG_CLOEXEC,
        );
        match result {
            Ok(message) => {
                let unexpected_control = ancillary.drain().count() != 0;
                if message.bytes == 0
                    || unexpected_control
                    || message
                        .flags
                        .intersects(ReturnFlags::CTRUNC | ReturnFlags::TRUNC)
                {
                    self.gui_state = GuiState::Lost;
                    self.revoke();
                    return Ok(());
                }
                match byte[0] {
                    0 => self.last_gui_heartbeat = Instant::now(),
                    1 => {
                        self.gui_state = GuiState::DisableRequested;
                        self.disable_requested = true;
                        self.revoke();
                    }
                    _ => {
                        self.gui_state = GuiState::Lost;
                        self.revoke();
                        return Err(invalid("Invalid GUI lifetime control"));
                    }
                }
            }
            Err(error) if error == rustix::io::Errno::AGAIN || error == rustix::io::Errno::INTR => {
                if self.last_gui_heartbeat.elapsed() > Duration::from_secs(30) {
                    self.gui_state = GuiState::Lost;
                    self.revoke();
                }
            }
            Err(error) => {
                self.gui_state = GuiState::Lost;
                self.revoke();
                return Err(error.into());
            }
        }
        Ok(())
    }
    /// Invoke BEFORE any allocation/route preparation can dispatch. Failed handoff stays an intent;
    /// losing a partial owner cannot restore the NeverDispatched state or authorize unmarking.
    pub fn begin_route_installation(&mut self) -> io::Result<RouteInstallTicket> {
        self.observe_gui()?;
        if self.gui_state != GuiState::Active || self.revoked {
            return Err(invalid("Original lifetime ended before route intent"));
        }
        self.attachment.validate_current()?;
        if !matches!(self.route, RouteOwnership::NeverDispatched) {
            return Err(invalid("Route intent already exists"));
        }
        let sequence = self.next_route_ticket;
        self.next_route_ticket = sequence
            .checked_add(1)
            .ok_or_else(|| invalid("Route ticket exhausted"))?;
        self.route = RouteOwnership::Intent { ticket: sequence };
        Ok(RouteInstallTicket { sequence })
    }
    pub(crate) fn close_before_reservation(&mut self) -> io::Result<()> {
        if !matches!(self.route, RouteOwnership::NeverDispatched) {
            return Err(invalid("An original reservation may have been dispatched"));
        }
        self.close_proven_no_allocation()
    }
    pub(crate) fn close_failed_reservation(
        &mut self,
        ticket: &RouteInstallTicket,
        proof: crate::route_executor::allocation::NeverAllocated,
    ) -> io::Result<()> {
        if proof.binding() != &self.attachment.binding
            || !matches!(self.route, RouteOwnership::Intent { ticket: original } if original == ticket.sequence)
        {
            return Err(invalid(
                "No-allocation proof requires the original reservation intent",
            ));
        }
        self.close_proven_no_allocation()
    }
    fn close_proven_no_allocation(&mut self) -> io::Result<()> {
        if self.offer_permit.is_some()
            || self.policy.is_some()
            || self.registry.is_some()
            || !self.metadata.is_empty()
            || self.packet_start_attempted
            || self.packet_owner.is_some()
            || self.packet_reporter.is_some()
            || self.allocation_id.is_some()
        {
            return Err(invalid("Preparation already acquired or offered resources"));
        }
        self.disable_requested = true;
        self.revoke_from_provider();
        self.packet_stream.take(); // This endpoint never entered a packet actor.
        self.route = RouteOwnership::PreparationClosedWithoutAllocation;
        self.preparation_close_pending = true;
        Ok(())
    }
    /// The allocator retains partial setup on failure. This method must receive its genuine lease,
    /// never a GUI boolean or deserialized PolicyReceipt. It does not start installation/activation.
    pub fn bind_network_owner(
        &mut self,
        ticket: &RouteInstallTicket,
        allocation: ClientNetworkAllocation,
    ) -> Result<(), (io::Error, ClientNetworkAllocation)> {
        let offer = allocation.offer();
        if offer.binding != self.attachment.binding
            || self
                .allocation_id
                .is_some_and(|saved| saved != offer.allocation_id)
            || self
                .policy
                .as_ref()
                .is_some_and(|saved| saved != &offer.policy)
        {
            return Err((
                invalid("Network allocation belongs to another operation"),
                allocation,
            ));
        }
        match &self.route {
            RouteOwnership::Intent { ticket: expected } if *expected == ticket.sequence => {
                self.route = RouteOwnership::Owned {
                    ticket: *expected,
                    allocation,
                };
                Ok(())
            }
            _ => Err((
                invalid("Route owner does not match the retained installation intent"),
                allocation,
            )),
        }
    }
    /// Called only with the retained root allocator's real reservation. The numeric policy is not
    /// GUI input. The enclosing allocator integration must retain its lock/journal and allocation ID.
    pub async fn offer_reserved_policy(
        &mut self,
        reservation: &mut ClientReservation,
    ) -> io::Result<()> {
        let offer = reservation.offer().clone();
        let allocation_id = offer.allocation_id;
        let policy = offer.policy;
        if self.revoked
            || self.policy.is_some()
            || self.reply.is_some()
            || self.offer_permit.is_some()
            || offer.binding != self.attachment.binding
            || !matches!(self.route, RouteOwnership::Intent { .. })
            || policy.transport_mark == 0
            || policy.route_table == 0
            || policy.rule_priority == 0
        {
            return Err(invalid("No new reserved policy can be offered"));
        }
        let registry = SocketRegistry::new(self.attachment.uid, policy.transport_mark)?;
        let reply = ControlSender::new(&ControlPacket::PolicyOffer {
            binding: self.attachment.binding.clone(),
            policy,
        })?;
        // The actual root reservation durably records possible offer dispatch before this writer
        // can observe a single byte. Store its noncloneable permit even across partial delivery.
        let permit = reservation
            .permit_policy_offer()
            .await
            .map_err(|_| invalid("Root offer intent could not be made durable"))?;
        self.offer_permit = Some(permit);
        self.registry = Some(registry);
        self.reply = Some(reply);
        self.allocation_id = Some(allocation_id);
        self.policy = Some(policy);
        Ok(())
    }
    pub fn ready_evidence(&self) -> io::Result<AuthenticatedUnderlayEvidence> {
        self.attachment.validate_current()?;
        let policy = self
            .policy
            .as_ref()
            .ok_or_else(|| invalid("Root policy is not reserved"))?;
        if self.revoked
            || !matches!(&*self.runtime.borrow(), RuntimeState::Ready { binding, policy: saved, revision }
            if binding.as_ref() == &self.attachment.binding && saved == policy && *revision == self.revision)
        {
            return Err(invalid("Runtime is not ready"));
        }
        self.verify_all_active()?;
        Ok(AuthenticatedUnderlayEvidence {
            attachment: self.attachment.clone(),
            allocation_id: self
                .allocation_id
                .ok_or_else(|| invalid("Allocation identity is absent"))?,
            policy: *policy,
            initial_revision: self.revision,
            runtime: self.runtime.clone(),
        })
    }
    fn verify_all_active(&self) -> io::Result<()> {
        let registry = self
            .registry
            .as_ref()
            .ok_or_else(|| invalid("Socket registry is absent"))?;
        for sequence in self.metadata.keys() {
            match registry.status(*sequence)? {
                Receipt::Assigned => registry.verify(*sequence)?,
                Receipt::Retired => {}
                _ => return Err(invalid("Socket protection or retirement is incomplete")),
            }
        }
        Ok(())
    }
    fn revoke(&mut self) {
        if !self.revoked && !self.provider_released && self.policy.is_some() {
            self.health_notice_pending = true;
        }
        self.revoked = true;
        self.runtime_tx.send_replace(RuntimeState::Revoked);
        if let Some(request) = self.registration.as_mut() {
            request.fail("Original helper authority was revoked".into());
        }
    }
    fn revoke_from_provider(&mut self) {
        self.revoked = true;
        self.runtime_tx.send_replace(RuntimeState::Revoked);
        if let Some(request) = self.registration.as_mut() {
            request.fail("Original Provider authority was revoked".into());
        }
    }
    pub fn channel_lost(&mut self) {
        self.revoke();
        self.alive_tx.send_replace(false);
        // Keep original registry and route owner. EOF is not a route/DNS/mark cleanup receipt.
    }
    /// At most one full frame/reply per call. The outer actor must also observe GUI EOF/Stop and
    /// expiry before calling; no separate task may read either original stream.
    pub fn try_progress(&mut self) -> io::Result<()> {
        if self.provider_closed_normally {
            return Ok(());
        }
        self.observe_gui()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| invalid("System clock cannot validate the original lease expiry"))?
            .as_secs();
        if now >= self.configuration.expires_at_unix_seconds {
            self.revoke();
        }
        if matches!(&*self.runtime.borrow(), RuntimeState::Ready { .. })
            && self.verify_all_active().is_err()
        {
            self.revoke();
        }
        if self.packet_join_needed() {
            self.revoke();
        }
        if self.revoked
            && let Some(owner) = &self.packet_owner
        {
            owner.stop_packets();
        }
        self.observe_registration()?;
        if let Some(reply) = self.reply.as_mut() {
            match reply.try_progress(&self.stream) {
                Ok(true) => {
                    self.reply.take();
                }
                Ok(false) => return Ok(()),
                Err(error) if transient(&error) => return Ok(()),
                Err(error) => {
                    self.channel_lost();
                    return Err(error);
                }
            }
        }
        if self.preparation_close_pending {
            self.queue(ControlPacket::PreparationClosed {
                binding: self.attachment.binding.clone(),
            })?;
            self.preparation_close_pending = false;
            return Ok(());
        }
        if self.final_ack_pending {
            let policy = self
                .policy
                .ok_or_else(|| invalid("Released policy is absent"))?;
            self.queue(ControlPacket::UnderlayReleaseAccepted {
                binding: self.attachment.binding.clone(),
                policy,
                coverage_revision: self.revision,
            })?;
            self.final_ack_pending = false;
            return Ok(());
        }
        if self.health_notice_pending
            && let Some(policy) = self.policy
        {
            self.queue(ControlPacket::HelperHealthLost {
                binding: self.attachment.binding.clone(),
                policy,
            })?;
            self.health_notice_pending = false;
            return Ok(());
        }
        if !self.registration_dispatched
            && let Some(request) = &self.registration
        {
            let owned = request.owned().clone();
            self.queue(ControlPacket::OwnedClientLink {
                binding: owned.binding,
                policy: owned.policy,
                ifindex: owned.ifindex,
                name: owned.name,
            })?;
            self.registration_dispatched = true;
            return Ok(());
        }
        let pristine = self.reader.is_pristine();
        match self.reader.try_progress(&self.stream) {
            Ok(false) => Ok(()),
            Err(error) if transient(&error) => Ok(()),
            Err(error)
                if error.kind() == io::ErrorKind::UnexpectedEof
                    && pristine
                    && (self.allocation_released
                        || matches!(
                            self.route,
                            RouteOwnership::PreparationClosedWithoutAllocation
                        ))
                    && !self.preparation_close_pending
                    && self.reply.is_none() =>
            {
                self.provider_closed_normally = true;
                self.alive_tx.send_replace(false);
                Ok(())
            }
            Err(error) => {
                self.channel_lost();
                Err(error)
            }
            Ok(true) => {
                let reader = std::mem::take(&mut self.reader);
                let frame = match reader.into_frame() {
                    Ok(frame) => frame,
                    Err(error) => {
                        self.channel_lost();
                        return Err(error);
                    }
                };
                let result = self.accept_frame(frame);
                if result.is_err() {
                    self.revoke();
                }
                result
            }
        }
    }
    fn accept_frame(&mut self, frame: ReceivedFrame) -> io::Result<()> {
        match frame {
            ReceivedFrame::Control(ControlPacket::OwnedClientLinkAccepted {
                binding,
                policy,
                ifindex,
                name,
            }) => self.settle_registration(
                OwnedClientLink {
                    binding,
                    policy,
                    ifindex,
                    name,
                },
                true,
            ),
            ReceivedFrame::Control(ControlPacket::OwnedClientLinkRejected {
                binding,
                policy,
                ifindex,
                name,
            }) => self.settle_registration(
                OwnedClientLink {
                    binding,
                    policy,
                    ifindex,
                    name,
                },
                false,
            ),
            ReceivedFrame::Descriptor {
                metadata,
                descriptor,
            } => self.accept_descriptor(metadata, descriptor),
            ReceivedFrame::Control(ControlPacket::QueryDescriptor { metadata }) => {
                if metadata.binding != self.attachment.binding || metadata.sequence == 0 {
                    return Err(invalid("Descriptor status binding changed"));
                }
                let state = if let Some(saved) = self.metadata.get(&metadata.sequence) {
                    if saved != &metadata {
                        return Err(invalid("Descriptor status operation changed"));
                    }
                    self.descriptor_state(metadata.sequence)?
                } else {
                    DescriptorState::Unknown
                };
                self.queue(ControlPacket::DescriptorStatus { metadata, state })
            }
            ReceivedFrame::Control(ControlPacket::ResolverReferencesClosed { metadata }) => {
                self.check_metadata(&metadata)?;
                if metadata.purpose != SocketPurpose::DisposableDns {
                    return Err(invalid(
                        "Only resolver sockets may close without restoration",
                    ));
                }
                // This authenticated assertion is the original resolver owner's close/join contract,
                // scoped to this operation. It is not a claim to inspect every process's FD table.
                self.registry
                    .as_mut()
                    .ok_or_else(|| invalid("Registry absent"))?
                    .retire_dns(metadata.sequence)?;
                self.queue(ControlPacket::DescriptorStatus {
                    metadata,
                    state: DescriptorState::Released,
                })
            }
            ReceivedFrame::Control(ControlPacket::TransportReferencesClosed { metadata }) => {
                self.check_metadata(&metadata)?;
                if metadata.purpose != SocketPurpose::ProviderTransport {
                    return Err(invalid("Transport retirement purpose changed"));
                }
                // Requires the parent's helper-socket-registry-retire.patch. This closes the helper
                // duplicate while marked after the actual runtime retired every original reference.
                self.registry
                    .as_mut()
                    .ok_or_else(|| invalid("Registry absent"))?
                    .retire_transport(metadata.sequence)?;
                self.queue(ControlPacket::DescriptorStatus {
                    metadata,
                    state: DescriptorState::Released,
                })
            }
            ReceivedFrame::Control(ControlPacket::UnderlayReady {
                binding,
                policy,
                coverage_revision,
            }) => {
                if self.revoked
                    || binding != self.attachment.binding
                    || self.policy.as_ref() != Some(&policy)
                    || coverage_revision <= self.revision
                {
                    return Err(invalid(
                        "Ready does not match the original underlay generation",
                    ));
                }
                self.verify_all_active()?;
                self.revision = coverage_revision;
                self.runtime_tx.send_replace(RuntimeState::Ready {
                    binding: Box::new(binding),
                    policy,
                    revision: coverage_revision,
                });
                Ok(())
            }
            ReceivedFrame::Control(ControlPacket::UnderlayRevoked {
                binding,
                policy,
                coverage_revision,
            }) => {
                if binding != self.attachment.binding
                    || self.policy.as_ref() != Some(&policy)
                    || coverage_revision <= self.revision
                {
                    return Err(invalid("Revocation binding changed"));
                }
                self.revision = coverage_revision;
                self.revoke_from_provider();
                Ok(())
            }
            ReceivedFrame::Control(ControlPacket::Stop { binding }) => {
                if binding != self.attachment.binding {
                    return Err(invalid("Stop binding changed"));
                }
                self.disable_requested = true;
                self.revoke_from_provider();
                Ok(())
            }
            ReceivedFrame::Control(ControlPacket::UnderlayReleased {
                binding,
                policy,
                coverage_revision,
            }) => {
                if binding != self.attachment.binding
                    || self.policy.as_ref() != Some(&policy)
                    || coverage_revision < self.revision
                    || !self.route_cleanup_confirmed
                    || (self.provider_released && coverage_revision != self.revision)
                    || !self.registry_quiescent()
                    || !self.all_entries_terminal()?
                {
                    return Err(invalid(
                        "Provider release arrived before exact local cleanup",
                    ));
                }
                self.revision = coverage_revision;
                self.provider_released = true;
                self.revoke_from_provider();
                if self.allocation_released {
                    self.queue(ControlPacket::UnderlayReleaseAccepted {
                        binding,
                        policy,
                        coverage_revision,
                    })?;
                }
                Ok(())
            }
            _ => Err(invalid("Unexpected helper control packet")),
        }
    }
    fn accept_descriptor(
        &mut self,
        metadata: DescriptorMetadata,
        descriptor: OwnedFd,
    ) -> io::Result<()> {
        if self.revoked || metadata.binding != self.attachment.binding || metadata.sequence == 0 {
            return Err(invalid("Descriptor binding is not active"));
        }
        if self.metadata.contains_key(&metadata.sequence) {
            // Provider must query a lost acknowledgment. A repeated SCM_RIGHTS transfer is rejected,
            // not treated as permission to execute another mark operation.
            return Err(invalid(
                "Descriptor was already delivered; query its retained operation",
            ));
        }
        validate_descriptor(&descriptor, self.attachment.uid, &metadata.identity)?;
        let purpose = match metadata.purpose {
            SocketPurpose::ProviderTransport => Purpose::ProviderTransport,
            SocketPurpose::DisposableDns => Purpose::DisposableDns,
        };
        let registry = self
            .registry
            .as_mut()
            .ok_or_else(|| invalid("No root policy was offered"))?;
        let receipt = registry.assign(metadata.sequence, purpose, descriptor)?;
        // Insert metadata even on an assigned-but-unconfirmed result; this exact FD remains owned.
        self.metadata.insert(metadata.sequence, metadata.clone());
        let state = match receipt {
            Receipt::Assigned => match registry.verify(metadata.sequence) {
                Ok(()) => DescriptorState::Protected,
                Err(_) => {
                    self.revoke();
                    DescriptorState::CleanupPending
                }
            },
            Receipt::Failed {
                cleanup_pending: true,
                ..
            } => {
                self.revoke();
                DescriptorState::CleanupPending
            }
            Receipt::Failed {
                cleanup_pending: false,
                ..
            } => {
                self.revoke();
                DescriptorState::Rejected
            }
            _ => {
                self.revoke();
                DescriptorState::CleanupPending
            }
        };
        self.queue(ControlPacket::DescriptorStatus { metadata, state })
    }
    fn check_metadata(&self, metadata: &DescriptorMetadata) -> io::Result<()> {
        if metadata.binding != self.attachment.binding
            || self.metadata.get(&metadata.sequence) != Some(metadata)
        {
            Err(invalid(
                "Descriptor operation identity changed or is unknown",
            ))
        } else {
            Ok(())
        }
    }
    fn descriptor_state(&mut self, sequence: u64) -> io::Result<DescriptorState> {
        let registry = self
            .registry
            .as_ref()
            .ok_or_else(|| invalid("Registry absent"))?;
        let state = match registry.status(sequence)? {
            Receipt::Assigned => {
                if registry.verify(sequence).is_ok() {
                    DescriptorState::Protected
                } else {
                    DescriptorState::CleanupPending
                }
            }
            Receipt::Failed {
                cleanup_pending: true,
                ..
            } => DescriptorState::CleanupPending,
            Receipt::Failed {
                cleanup_pending: false,
                ..
            } => DescriptorState::Rejected,
            Receipt::Restored(_) | Receipt::NoOwnedMutation | Receipt::Retired => {
                DescriptorState::Released
            }
        };
        if state == DescriptorState::CleanupPending {
            self.revoke();
        }
        Ok(state)
    }
    fn queue(&mut self, packet: ControlPacket) -> io::Result<()> {
        if self.reply.is_some() {
            return Err(invalid("Original reply is still pending"));
        }
        self.reply = Some(ControlSender::new(&packet)?);
        Ok(())
    }
    /// Caller first joins the actual packet owner. This dispatcher never accepts a serialized
    /// route receipt: it starts/awaits its own concrete lease's ordinary Disable operation.
    pub fn start_network_close(&mut self) -> io::Result<()> {
        if !self.disable_requested {
            return Err(invalid(
                "Transport loss is not explicit disable; suspend instead",
            ));
        }
        if !self.packet_joined {
            return Err(invalid(
                "Join the original packet owner before network closure",
            ));
        }
        self.revoke();
        if self.network_close_started {
            return Ok(());
        }
        match &mut self.route {
            RouteOwnership::NeverDispatched => {
                self.route_cleanup_confirmed = true;
                Ok(())
            }
            RouteOwnership::PreparationClosedWithoutAllocation => {
                Err(invalid("Preparation has no network allocation"))
            }
            RouteOwnership::Intent { .. } => Err(invalid(
                "Partial allocation/route owner still requires reconciliation",
            )),
            RouteOwnership::Owned { allocation, .. } => {
                allocation.start_close_network().map_err(|_| {
                    invalid("Original network closure could not start; retain its owner")
                })?;
                self.network_close_started = true;
                Ok(())
            }
        }
    }
    /// After actual packet admission has stopped, request only the existing owner's transport-loss
    /// policy. Keep interception/unreachable routes, DNS, marks and allocation while intent remains.
    pub async fn start_transport_suspension(&mut self) -> io::Result<()> {
        if self.disable_requested {
            return Err(invalid("Explicit disable owns cleanup instead"));
        }
        if !self.packet_joined {
            return Err(invalid(
                "Join stopped packet workers before suspension confirmation",
            ));
        }
        self.revoke();
        match &mut self.route {
            RouteOwnership::Owned { allocation, .. } => allocation
                .transport_lost()
                .await
                .map_err(|_| invalid("Retained suspension could not start")),
            RouteOwnership::NeverDispatched
            | RouteOwnership::PreparationClosedWithoutAllocation => Ok(()),
            RouteOwnership::Intent { .. } => Err(invalid(
                "Partial allocation must be retained through authority loss",
            )),
        }
    }
    pub async fn start_route_preparation(&mut self) -> io::Result<()> {
        self.ready_evidence()?.validate_current()?;
        let RouteOwnership::Owned { allocation, .. } = &mut self.route else {
            return Err(invalid("Original allocation is absent"));
        };
        allocation
            .start_route_preparation()
            .await
            .map_err(|_| invalid("Original route preparation could not start"))
    }
    pub async fn wait_route_preparation(&mut self) -> io::Result<()> {
        let RouteOwnership::Owned { allocation, .. } = &mut self.route else {
            return Err(invalid("Original allocation is absent"));
        };
        let receipt = allocation
            .wait_route_operation()
            .await
            .map_err(|_| invalid("Original route preparation did not join"))?;
        if receipt.phase != PolicyPhase::PreparedTunDown || !receipt.errors.is_empty() {
            return Err(invalid("Original down-link preparation is incomplete"));
        }
        Ok(())
    }
    pub async fn start_packet_owner(&mut self) -> io::Result<()> {
        if self.packet_start_attempted || self.revoked {
            return Err(invalid("Packet owner cannot be replaced"));
        }
        let RouteOwnership::Owned { allocation, .. } = &mut self.route else {
            return Err(invalid("Original allocation is absent"));
        };
        let prepared = allocation
            .prepare_packet_start()
            .await
            .map_err(|_| invalid("Original packet preparation unavailable"))?;
        let stream = self.take_packet_transport()?;
        self.packet_start_attempted = true;
        self.packet_joined = false;
        match HelperPacketOwner::start(stream, prepared) {
            Ok(owner) => {
                self.packet_owner = Some(owner);
                Ok(())
            }
            Err(failure) => {
                // HelperPacketOwner performs every fallible setup step before spawning its owner.
                self.packet_reporter = Some(PrePacketReporter::new(failure.transport));
                self.packet_joined = true;
                self.packet_failure = Some(failure.error.to_string());
                self.revoke();
                Err(failure.error)
            }
        }
    }
    pub async fn wait_packet_ready(&mut self) -> io::Result<()> {
        if self.packet_readiness.is_some() {
            return Ok(());
        }
        let owner = self
            .packet_owner
            .as_mut()
            .ok_or_else(|| invalid("Original packet owner is absent"))?;
        self.packet_readiness = Some(owner.wait_ready().await?);
        Ok(())
    }
    pub fn start_packet_activation(&mut self) -> io::Result<()> {
        self.ready_evidence()?.validate_current()?;
        let RouteOwnership::Owned { allocation, .. } = &mut self.route else {
            return Err(invalid("Original allocation is absent"));
        };
        let readiness = self
            .packet_readiness
            .take()
            .ok_or_else(|| invalid("Original sealed packet readiness is absent"))?;
        match allocation.start_packet_activation(readiness) {
            Ok(()) => Ok(()),
            Err(failure) => {
                self.packet_readiness = Some(*failure.value);
                Err(invalid("Original packet activation could not start"))
            }
        }
    }
    pub async fn wait_packet_activation_start(&mut self) -> io::Result<()> {
        let RouteOwnership::Owned { allocation, .. } = &mut self.route else {
            return Err(invalid("Original allocation is absent"));
        };
        allocation
            .wait_packet_activation_start()
            .await
            .map_err(|_| invalid("Original activation-start owner did not complete"))
    }
    pub async fn wait_packet_activation(&mut self) -> io::Result<()> {
        let RouteOwnership::Owned { allocation, .. } = &mut self.route else {
            return Err(invalid("Original allocation is absent"));
        };
        let receipt = allocation
            .wait_route_operation()
            .await
            .map_err(|_| invalid("Original packet activation did not join"))?;
        if receipt.phase != PolicyPhase::PolicyInstalled || !receipt.errors.is_empty() {
            return Err(invalid("Original forwarding route is not installed"));
        }
        if !self.packet_activation_published {
            self.packet_owner
                .as_ref()
                .ok_or_else(|| invalid("Packet owner is absent"))?
                .publish_active()?;
            self.packet_activation_published = true;
        }
        Ok(())
    }
    pub fn stop_packet_admission(&self) {
        if let Some(owner) = &self.packet_owner {
            owner.stop_packets();
        }
    }
    pub async fn wait_packet_stop(&mut self) -> io::Result<()> {
        if self.packet_joined {
            return Ok(());
        }
        let owner = self
            .packet_owner
            .as_mut()
            .ok_or_else(|| invalid("Started packet owner is missing"))?;
        let closure = owner.wait_stopped().await?;
        if closure.owner().binding != self.attachment.binding
            || Some(closure.owner().allocation_id) != self.allocation_id
        {
            return Err(invalid("Packet closure belongs to another allocation"));
        }
        self.packet_failure = closure.error().map(str::to_owned);
        self.packet_joined = true;
        self.packet_readiness.take();
        Ok(())
    }
    pub async fn publish_packet_suspended(
        &mut self,
        deadline: tokio::time::Instant,
    ) -> io::Result<bool> {
        if !self.suspension_confirmed || !self.packet_joined {
            return Err(invalid("Suspension has not actually joined"));
        }
        let RouteOwnership::Owned { allocation, .. } = &mut self.route else {
            return Err(invalid("Original allocation is absent"));
        };
        let receipt = allocation
            .suspended_policy()
            .await
            .map_err(|_| invalid("Exact suspended policy receipt unavailable"))?;
        self.packet_owner
            .as_mut()
            .ok_or_else(|| invalid("Original packet owner is absent"))?
            .publish_suspended(&receipt, deadline)
            .await
    }
    pub async fn publish_packet_network_closed(
        &mut self,
        deadline: tokio::time::Instant,
    ) -> io::Result<bool> {
        if !self.route_cleanup_confirmed || !self.packet_joined {
            return Err(invalid("Network closure has not actually joined"));
        }
        if self.packet_owner.is_none() && self.packet_reporter.is_none() {
            self.packet_reporter = Some(PrePacketReporter::new(self.take_packet_transport()?));
        }
        let RouteOwnership::Owned { allocation, .. } = &mut self.route else {
            return Err(invalid("Original allocation is absent"));
        };
        let receipt = allocation
            .wait_network_close()
            .await
            .map_err(|_| invalid("Network closure receipt unavailable"))?;
        if let Some(owner) = &mut self.packet_owner {
            owner.publish_network_closed(receipt, deadline).await
        } else {
            self.packet_reporter
                .as_mut()
                .ok_or_else(|| invalid("Original pre-packet reporter is absent"))?
                .publish_network_closed(receipt, deadline)
                .await
        }
    }
    pub async fn publish_packet_closed(
        &mut self,
        deadline: tokio::time::Instant,
    ) -> io::Result<bool> {
        if self.packet_owner.is_none() && self.packet_reporter.is_none() {
            self.packet_reporter = Some(PrePacketReporter::new(self.take_packet_transport()?));
        }
        let receipt = self
            .released_receipt
            .as_ref()
            .ok_or_else(|| invalid("Actual terminal allocation receipt is absent"))?;
        if let Some(owner) = &mut self.packet_owner {
            owner.publish_closed(receipt, deadline).await
        } else {
            self.packet_reporter
                .as_mut()
                .ok_or_else(|| invalid("Original pre-packet reporter is absent"))?
                .publish_closed(receipt, deadline)
                .await
        }
    }
    /// Re-await the same retained route operation after a canceled waiter; never restart it merely
    /// because its first caller did not receive a reply.
    pub async fn wait_transport_suspension(&mut self) -> io::Result<()> {
        match &mut self.route {
            RouteOwnership::Owned { allocation, .. } => {
                let receipt = allocation
                    .wait_route_operation()
                    .await
                    .map_err(|_| invalid("Original suspension operation remains unresolved"))?;
                if receipt.phase != PolicyPhase::SuspendedFailClosed || !receipt.errors.is_empty() {
                    return Err(invalid("Both-family fail-closed policy is not confirmed"));
                }
                self.suspension_confirmed = true;
                Ok(())
            }
            RouteOwnership::NeverDispatched
            | RouteOwnership::PreparationClosedWithoutAllocation => Ok(()),
            RouteOwnership::Intent { .. } => Err(invalid(
                "Partial allocation must be retained through authority loss",
            )),
        }
    }
    pub async fn wait_network_close(&mut self) -> io::Result<()> {
        match &mut self.route {
            RouteOwnership::NeverDispatched if self.route_cleanup_confirmed => Ok(()),
            RouteOwnership::Owned { allocation, .. } => {
                let closure = match allocation.wait_network_close().await {
                    Ok(closure) => closure,
                    Err(_) => {
                        self.network_close_started = false;
                        return Err(invalid("Actual network closure did not complete"));
                    }
                };
                if closure.offer().binding != self.attachment.binding
                    || self
                        .allocation_id
                        .is_some_and(|id| id != closure.offer().allocation_id)
                    || self
                        .policy
                        .as_ref()
                        .is_some_and(|p| p != &closure.offer().policy)
                {
                    return Err(invalid("Network closure belongs to another allocation"));
                }
                self.route_cleanup_confirmed = true;
                Ok(())
            }
            _ => Err(invalid("No joined network closure is available")),
        }
    }
    /// Only the joined concrete route owner above can set route_cleanup_confirmed after dispatch.
    /// A lost reply can invoke this again: the original registry retains each restoration receipt.
    pub fn restore_owned_transports(&mut self) -> io::Result<()> {
        if !self.route_cleanup_confirmed {
            return Err(invalid("Original route/DNS cleanup is not confirmed"));
        }
        let Some(registry) = self.registry.as_mut() else {
            return Ok(());
        };
        let mut failed = false;
        for (sequence, metadata) in &self.metadata {
            if metadata.purpose == SocketPurpose::ProviderTransport
                && registry.restore_transport(*sequence).is_err()
            {
                failed = true;
            }
        }
        if failed {
            Err(invalid("One or more original transport marks remain owned"))
        } else {
            Ok(())
        }
    }
    fn all_entries_terminal(&self) -> io::Result<bool> {
        let Some(registry) = &self.registry else {
            return Ok(true);
        };
        for sequence in self.metadata.keys() {
            if !matches!(
                registry.status(*sequence)?,
                Receipt::Restored(_) | Receipt::NoOwnedMutation | Receipt::Retired
            ) {
                return Ok(false);
            }
        }
        Ok(true)
    }
    pub fn take_underlay_release(&mut self) -> io::Result<AuthenticatedUnderlayRelease> {
        if self.release_evidence_taken
            || !self.provider_released
            || !self.route_cleanup_confirmed
            || !self.registry_quiescent()
            || !self.all_entries_terminal()?
        {
            return Err(invalid(
                "Exact underlay completion evidence is not available",
            ));
        }
        let evidence = AuthenticatedUnderlayRelease {
            binding: self.attachment.binding.clone(),
            allocation_id: self
                .allocation_id
                .ok_or_else(|| invalid("Allocation is absent"))?,
            policy: self.policy.ok_or_else(|| invalid("Policy is absent"))?,
        };
        self.release_evidence_taken = true;
        Ok(evidence)
    }
    pub fn start_allocation_release(&mut self) -> io::Result<()> {
        if self.pending_release_proof.is_none() {
            self.pending_release_proof = Some(self.take_underlay_release()?);
        }
        let RouteOwnership::Owned { allocation, .. } = &mut self.route else {
            return Err(invalid("Original network allocation remains unresolved"));
        };
        let release = self
            .pending_release_proof
            .take()
            .expect("checked original release proof");
        // Failed final journaling retains this exact release token inside the actual allocation.
        match allocation.start_release_after_underlay(release) {
            Ok(()) => Ok(()),
            Err(failure) => {
                self.pending_release_proof = Some(*failure.value);
                Err(invalid("Original allocation release could not start"))
            }
        }
    }
    pub fn start_retry_allocation_release(&mut self) -> io::Result<()> {
        let RouteOwnership::Owned { allocation, .. } = &mut self.route else {
            return Err(invalid("Allocation owner is absent"));
        };
        allocation
            .start_retry_release()
            .map_err(|_| invalid("Original allocation release remains pending"))
    }
    pub async fn wait_allocation_release(&mut self) -> io::Result<()> {
        let RouteOwnership::Owned { allocation, .. } = &mut self.route else {
            return Err(invalid("Allocation owner is absent"));
        };
        let receipt = allocation
            .wait_allocation_release()
            .await
            .map_err(|_| invalid("Original allocation release did not complete"))?;
        self.accept_allocation_release(receipt)
    }
    pub async fn release_never_offered(&mut self) -> io::Result<()> {
        if self.offer_permit.is_some()
            || self.policy.is_some()
            || !self.metadata.is_empty()
            || !self.route_cleanup_confirmed
            || !self.packet_joined
        {
            return Err(invalid(
                "Preparation may have been offered; actual underlay release is required",
            ));
        }
        let RouteOwnership::Owned { allocation, .. } = &mut self.route else {
            return Err(invalid("Original preparation owner is absent"));
        };
        let receipt = allocation
            .release_never_offered()
            .await
            .map_err(|_| invalid("Original preparation release remains pending"))?;
        if receipt.binding() != &self.attachment.binding {
            return Err(invalid("Preparation release binding changed"));
        }
        self.allocation_id = Some(receipt.allocation_id());
        self.released_receipt = Some(receipt);
        self.allocation_released = true;
        self.preparation_close_pending = true;
        Ok(())
    }
    fn accept_allocation_release(&mut self, receipt: ReleasedClientAllocation) -> io::Result<()> {
        if receipt.binding() != &self.attachment.binding
            || Some(receipt.allocation_id()) != self.allocation_id
            || self.policy.as_ref() != Some(receipt.policy())
            || !self.provider_released
            || !self.registry_quiescent()
        {
            return Err(invalid("Final allocation release binding changed"));
        }
        self.allocation_released = true;
        self.released_receipt = Some(receipt);
        self.final_ack_pending = true;
        Ok(())
    }
    /// Reports only actual helper-local closure. Resolver descriptors remain pending until their
    /// exact authenticated close/join acknowledgments arrive, even after route cleanup succeeds.
    pub fn enqueue_cleanup_status(&mut self) -> io::Result<()> {
        let mut marks_restored = true;
        let mut descriptors_closed = true;
        if let Some(registry) = &self.registry {
            for (sequence, metadata) in &self.metadata {
                let receipt = registry.status(*sequence)?;
                match metadata.purpose {
                    SocketPurpose::ProviderTransport => {
                        marks_restored &= matches!(
                            receipt,
                            Receipt::Restored(_) | Receipt::NoOwnedMutation | Receipt::Retired
                        )
                    }
                    SocketPurpose::DisposableDns => {
                        descriptors_closed &= receipt == Receipt::Retired
                    }
                }
            }
            descriptors_closed &= registry.is_quiescent();
        }
        self.queue(ControlPacket::CleanupStatus {
            binding: self.attachment.binding.clone(),
            routes_removed: self.route_cleanup_confirmed,
            dns_removed: self.route_cleanup_confirmed,
            marks_restored,
            descriptors_closed,
        })
    }
    pub fn registry_quiescent(&self) -> bool {
        self.registry
            .as_ref()
            .is_none_or(SocketRegistry::is_quiescent)
    }
}
fn validate_descriptor(fd: &OwnedFd, uid: u32, expected: &SocketIdentity) -> io::Result<()> {
    let stat = rustix::fs::fstat(fd)?;
    if stat.st_uid != uid || stat.st_dev != expected.device || stat.st_ino != expected.inode {
        return Err(invalid("Transferred descriptor kernel identity changed"));
    }
    let sock = SockRef::from(fd);
    let observed = match (sock.domain()?, sock.r#type()?, sock.protocol()?) {
        (Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)) => SocketKind::UdpV4,
        (Domain::IPV6, Type::DGRAM, Some(Protocol::UDP)) => SocketKind::UdpV6,
        (Domain::IPV4, Type::STREAM, Some(Protocol::TCP)) => SocketKind::TcpV4,
        (Domain::IPV6, Type::STREAM, Some(Protocol::TCP)) => SocketKind::TcpV6,
        _ => {
            return Err(invalid(
                "Transferred descriptor is not an IP TCP/UDP socket",
            ));
        }
    };
    if observed != expected.kind {
        return Err(invalid("Transferred socket purpose/type changed"));
    }
    Ok(())
}
fn transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
#[path = "client_helper_dispatcher_tests.rs"]
mod tests;
