//! Unprivileged adapter for the original helper child and its authenticated private packet stream.
//! Requires client-two-phase-cleanup.patch; it never opens TUN, changes routes or discovers a Provider.
#![forbid(unsafe_code)]
use crate::client::{
    Acquisition, ClientNetworkLease, ClientRouteBackend, Failure, ReleasedUnderlayProof,
    RouteClosure, StopContext, Suspension, TransportExclusionGuard,
};
use crate::client_helper_launcher::{ChildWait, ClientHelperChild};
use crate::client_packet_protocol::{
    Frame, FrameReader, FrameWriter, PacketBinding, PacketPolicy, Phase, QUEUE_PACKETS, invalid,
};
use crate::underlay_wire::LeaseBinding;
use centeral_sdk::vpn::{ClientConfiguration, ExitNetwork};
use std::io;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout_at};

const SETTLEMENT_WAIT: Duration = Duration::from_secs(5);
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Intent {
    Forward,
    Suspend,
    Disable,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Progress {
    active: bool,
    suspended: bool,
    network_closed: bool,
    closed: bool,
    // Separate evidence: this never rewrites an absent CVIP receipt as a received frame.
    provider_closed: bool,
    child_joined: bool,
    child_success: bool,
    error: Option<String>,
}
struct Completion {
    progress: Progress,
}

/// The authority hands off the original child only after its actual bound exclusion is ready.
#[must_use = "acquire or retain and close the original prepared helper child"]
pub struct HelperClientRouteBackend {
    pending: Option<oneshot::Receiver<PreparedHelperFrontend>>,
}
#[must_use = "a rejected handoff retains the original child and must be settled by its sender"]
pub struct PreparedHelperFrontend {
    pub child: ClientHelperChild,
    pub binding: LeaseBinding,
    pub configuration: ClientConfiguration,
}
impl HelperClientRouteBackend {
    pub fn channel() -> (Self, oneshot::Sender<PreparedHelperFrontend>) {
        let (sender, receiver) = oneshot::channel();
        (
            Self {
                pending: Some(receiver),
            },
            sender,
        )
    }
}
impl ClientRouteBackend for HelperClientRouteBackend {
    type Lease = HelperClientNetworkLease;
    async fn acquire(
        &mut self,
        network: &ExitNetwork,
        proof: &TransportExclusionGuard,
        stop: StopContext,
        deadline: Instant,
    ) -> Acquisition<Self::Lease> {
        let Some(receiver) = self.pending.as_mut() else {
            return Acquisition::Failed {
                failure: Failure::Backend,
                cleanup: None,
            };
        };
        let prepared = match timeout_at(deadline, &mut *receiver).await {
            Ok(Ok(prepared)) => {
                self.pending.take();
                prepared
            }
            _ => {
                // Close admission before returning. A racing send that already succeeded is
                // drained into cleanup; a later send returns the original Child to its sender.
                receiver.close();
                let delivered = receiver.try_recv();
                self.pending.take();
                match delivered {
                    Ok(prepared) => prepared,
                    Err(_) => {
                        return Acquisition::Failed {
                            failure: Failure::Backend,
                            cleanup: None,
                        };
                    }
                }
            }
        };
        let valid = proof.valid_for_underlay(&prepared.binding)
            && prepared.configuration.network == *network
            && prepared.binding.is_valid()
            && prepared.configuration.digest().ok().as_ref()
                == Some(&prepared.binding.config_digest);
        // Once the original child exists, even invalid setup returns its retained cleanup lease.
        let mut lease = HelperClientNetworkLease::spawn(prepared, stop.clone(), valid);
        if !valid {
            lease.stop_packets();
            return Acquisition::Failed {
                failure: Failure::Protocol,
                cleanup: Some(lease),
            };
        }
        loop {
            let state = lease.progress.borrow().clone();
            if stop.requested() || state.error.is_some() || state.suspended || state.network_closed
            {
                lease.stop_packets();
                return Acquisition::Failed {
                    failure: Failure::Backend,
                    cleanup: Some(lease),
                };
            }
            if state.active {
                return Acquisition::Ready(lease);
            }
            match timeout_at(deadline, lease.progress.changed()).await {
                Ok(Ok(())) => {}
                _ => {
                    lease.stop_packets();
                    return Acquisition::Failed {
                        failure: Failure::HandshakeTimeout,
                        cleanup: Some(lease),
                    };
                }
            }
        }
    }
}

#[must_use = "retain through network closure, original exclusion release and helper child join"]
pub struct HelperClientNetworkLease {
    child: Arc<Mutex<ClientHelperChild>>,
    binding: LeaseBinding,
    released: watch::Sender<Option<ReleasedUnderlayProof>>,
    policy: Option<PacketPolicy>,
    admission: Arc<AtomicBool>,
    packet_stopped: watch::Sender<bool>,
    intent: watch::Sender<Intent>,
    outgoing: mpsc::Sender<Vec<u8>>,
    incoming: Mutex<mpsc::Receiver<Vec<u8>>>,
    progress: watch::Receiver<Progress>,
    task: Option<JoinHandle<Completion>>,
    completion: Option<Progress>,
    join_failed: bool,
}
impl HelperClientNetworkLease {
    pub fn retained_failure(&self) -> Option<String> {
        match self.completion.as_ref() {
            Some(state) => state.error.clone(),
            None => self.progress.borrow().error.clone(),
        }
    }
    fn spawn(prepared: PreparedHelperFrontend, stop: StopContext, allow_start: bool) -> Self {
        let policy = PacketPolicy::new(prepared.configuration.clone()).ok();
        let child = Arc::new(Mutex::new(prepared.child));
        let actor_child = Arc::clone(&child);
        let binding = prepared.binding.clone();
        let (released, release_watch) = watch::channel(None);
        let admission = Arc::new(AtomicBool::new(false));
        let (packet_stopped, _) = watch::channel(false);
        let actor_stopped = packet_stopped.clone();
        let (intent, intentions) = watch::channel(Intent::Forward);
        let (outgoing, packets_to_helper) = mpsc::channel(QUEUE_PACKETS);
        let (packets_from_helper, incoming) = mpsc::channel(QUEUE_PACKETS);
        let (progress_tx, progress) = watch::channel(Progress::default());
        let admitted = Arc::clone(&admission);
        let actor_policy = policy.clone();
        let task = tokio::spawn(async move {
            frontend(
                FrontendOwner {
                    binding: prepared.binding,
                    child: actor_child,
                    policy: actor_policy,
                    allow_start,
                },
                FrontendControl {
                    stop,
                    intent: intentions,
                    admission: admitted,
                    packet_stopped: actor_stopped,
                    released: release_watch,
                    progress: progress_tx,
                },
                FrontendPackets {
                    outgoing: packets_to_helper,
                    incoming: packets_from_helper,
                },
            )
            .await
        });
        Self {
            child,
            binding,
            released,
            policy,
            admission,
            packet_stopped,
            intent,
            outgoing,
            incoming: Mutex::new(incoming),
            progress,
            task: Some(task),
            completion: None,
            join_failed: false,
        }
    }
    fn request(&self, next: Intent) {
        self.admission.store(false, Ordering::Release);
        self.packet_stopped.send_replace(true);
        self.intent.send_if_modified(|intent| {
            if next > *intent {
                *intent = next;
                true
            } else {
                false
            }
        });
    }
    async fn observe_until(
        &mut self,
        deadline: Instant,
        ready: impl Fn(&Progress) -> bool,
    ) -> Progress {
        loop {
            if let Some(state) = self.completion.as_ref() {
                return state.clone();
            }
            let state = self.progress.borrow().clone();
            if ready(&state) || self.progress.has_changed().is_err() {
                return state;
            }
            if !matches!(
                timeout_at(deadline, self.progress.changed()).await,
                Ok(Ok(()))
            ) {
                return self.progress.borrow().clone();
            }
        }
    }
    async fn reconcile_finished_actor(&mut self) {
        if !self.task.as_ref().is_some_and(JoinHandle::is_finished) {
            return;
        }
        let result = self.task.as_mut().expect("finished task retained").await;
        self.task.take();
        match result {
            Ok(result) => self.completion = Some(result.progress),
            Err(error) => {
                self.join_failed = true;
                let mut state = self.progress.borrow().clone();
                state
                    .error
                    .get_or_insert_with(|| format!("Original helper status task failed: {error}"));
                self.completion = Some(state);
            }
        }
    }
}
impl ClientNetworkLease for HelperClientNetworkLease {
    fn stop_packets(&self) {
        self.request(Intent::Suspend);
    }
    async fn recv(&self, packet: &mut [u8]) -> io::Result<usize> {
        if !self.admission.load(Ordering::Acquire) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let mut receiver = self.incoming.lock().await;
        let mut stopped = self.packet_stopped.subscribe();
        if *stopped.borrow() || !self.admission.load(Ordering::Acquire) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let bytes = tokio::select! {
            biased;
            _ = stopped.changed() => return Err(io::ErrorKind::NotConnected.into()),
            value = receiver.recv() => value.ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?,
        };
        if !self.admission.load(Ordering::Acquire) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        if bytes.len() > packet.len() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        packet[..bytes.len()].copy_from_slice(&bytes);
        Ok(bytes.len())
    }
    async fn send(&self, packet: &[u8]) -> io::Result<usize> {
        if !self.admission.load(Ordering::Acquire) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        self.policy
            .as_ref()
            .ok_or_else(|| invalid("Packet policy is unavailable"))?
            .validate(packet, false)?;
        let mut stopped = self.packet_stopped.subscribe();
        if *stopped.borrow() || !self.admission.load(Ordering::Acquire) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let permit = tokio::select! {
            biased;
            _ = stopped.changed() => return Err(io::ErrorKind::NotConnected.into()),
            result = self.outgoing.reserve() => result.map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?,
        };
        if !self.admission.load(Ordering::Acquire) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        permit.send(packet.to_vec());
        Ok(packet.len())
    }
    async fn suspend_forwarding(&mut self) -> Suspension {
        self.request(Intent::Suspend);
        let state = self
            .observe_until(Instant::now() + SETTLEMENT_WAIT, |state| {
                state.suspended || state.network_closed
            })
            .await;
        Suspension {
            packets_stopped: !self.admission.load(Ordering::Acquire),
            workers_joined: state.suspended,
            interception_retained: state.suspended && !state.network_closed,
            unreachable_defaults_active: state.suspended && !state.network_closed,
        }
    }
    async fn shutdown(&mut self) -> RouteClosure {
        self.request(Intent::Disable);
        self.reconcile_finished_actor().await;
        if let Some(state) = self.completion.as_mut() {
            // The original Child remains owned even if the status task panicked. No replacement
            // child or inferred network receipt is used to recover this cleanup attempt.
            if !state.child_joined {
                advance_child(&mut *self.child.lock().await, Intent::Disable, state).await;
            }
        }
        let state = self
            .observe_until(Instant::now() + SETTLEMENT_WAIT, network_closure_observed)
            .await;
        let network_closed = network_closure_observed(&state);
        RouteClosure {
            packets_stopped: !self.admission.load(Ordering::Acquire),
            workers_joined: network_closed,
            tun_closed: network_closed,
            routes_restored: network_closed,
            dns_restored: network_closed,
        }
    }
    async fn finish_after_exclusion(
        &mut self,
        released: &ReleasedUnderlayProof,
    ) -> Option<RouteClosure> {
        // This proof is sealed by the client only after the original lifetime retains a real,
        // exact Closed status. Neither a packet EOF nor a child exit can enter this path alone.
        if !released.valid_for(&self.binding) {
            return None;
        }
        self.request(Intent::Disable);
        self.released.send_replace(Some(released.clone()));
        let deadline = Instant::now() + SETTLEMENT_WAIT;
        self.reconcile_finished_actor().await;
        if let Some(task) = self.task.as_mut() {
            let Ok(result) = timeout_at(deadline, task).await else {
                return None;
            };
            self.task.take();
            match result {
                Ok(result) => self.completion = Some(result.progress),
                Err(error) => {
                    self.join_failed = true;
                    let mut state = self.progress.borrow().clone();
                    state.error.get_or_insert_with(|| {
                        format!("Original helper status task failed: {error}")
                    });
                    self.completion = Some(state);
                }
            }
        }
        let state = self.completion.as_mut()?;
        accept_provider_closure(state, released, &self.binding);
        // A failed status task still leaves this exact Child in the lease. Reap it normally;
        // the Provider receipt proves network cleanup, not process exit or frontend task join.
        while !state.child_joined {
            if Instant::now() >= deadline {
                return None;
            }
            advance_child(&mut *self.child.lock().await, Intent::Disable, state).await;
            if !state.child_joined {
                tokio::time::sleep_until(
                    (Instant::now() + Duration::from_millis(20)).min(deadline),
                )
                .await;
            }
        }
        completed_route(state, self.task.is_none())
    }
    fn lifecycle_failed(&self) -> bool {
        self.join_failed
            || self
                .completion
                .as_ref()
                .is_some_and(|state| !state.child_success || state.error.is_some())
    }
}

struct FrontendOwner {
    binding: LeaseBinding,
    child: Arc<Mutex<ClientHelperChild>>,
    policy: Option<PacketPolicy>,
    allow_start: bool,
}
struct FrontendControl {
    stop: StopContext,
    intent: watch::Receiver<Intent>,
    admission: Arc<AtomicBool>,
    packet_stopped: watch::Sender<bool>,
    released: watch::Receiver<Option<ReleasedUnderlayProof>>,
    progress: watch::Sender<Progress>,
}
/// These are the original bounded FIFO endpoints, moved once into their reader.
struct FrontendPackets {
    outgoing: mpsc::Receiver<Vec<u8>>,
    incoming: mpsc::Sender<Vec<u8>>,
}

async fn frontend(
    owner: FrontendOwner,
    control: FrontendControl,
    packets: FrontendPackets,
) -> Completion {
    let FrontendOwner {
        binding,
        child,
        policy,
        allow_start,
    } = owner;
    let FrontendControl {
        stop,
        mut intent,
        admission,
        packet_stopped,
        mut released,
        progress,
    } = control;
    let FrontendPackets {
        mut outgoing,
        incoming,
    } = packets;
    let mut state = Progress::default();
    let socket = child
        .lock()
        .await
        .take_packet_transport()
        .and_then(|stream| {
            stream.set_nonblocking(true)?;
            UnixStream::from_std(stream)
        });
    let mut connection = match socket {
        Ok(stream) => Some(stream.into_split()),
        Err(error) => {
            state.error = Some(error.to_string());
            None
        }
    };
    if policy.is_none() {
        state.error = Some("Invalid helper packet configuration".into());
    }
    let mut reader = FrameReader::default();
    let mut writer = FrameWriter::default();
    let mut owner: Option<PacketBinding> = None;
    let mut start_pending = false;
    let mut start_written = false;
    let mut suspend_sent = false;
    let mut read_open = connection.is_some();
    let mut write_open = connection.is_some();
    let mut selected_intent = if allow_start {
        Intent::Forward
    } else {
        Intent::Suspend
    };
    let mut interface_index = None;
    let mut heartbeat = tokio::time::interval(Duration::from_secs(5));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    progress.send_replace(state.clone());
    loop {
        if let Some(proof) = released.borrow().as_ref() {
            accept_provider_closure(&mut state, proof, &binding);
        }
        if state.provider_closed {
            selected_intent = Intent::Disable;
        }
        selected_intent = selected_intent.max(*intent.borrow());
        if intent.has_changed().is_err() || stop.requested() || state.error.is_some() {
            selected_intent = selected_intent.max(Intent::Suspend);
        }
        if stop.reason() == Some(crate::client::DisconnectIntent::DisableRequested) {
            selected_intent = Intent::Disable;
        }
        // A permanently failed parser cannot drain a terminal CVIP frame. Close that packet
        // connection so the helper can observe failure; keep the original child/control owner.
        if !read_open {
            connection.take();
            write_open = false;
        }
        if selected_intent != Intent::Forward {
            admission.store(false, Ordering::Release);
            packet_stopped.send_replace(true);
            outgoing.close();
            // Discard only queued complete datagrams. An in-flight frame remains in writer.
            while outgoing.try_recv().is_ok() {}
            if write_open && writer.idle() && !suspend_sent {
                if let Err(error) = writer.enqueue(Frame::Suspend) {
                    state.error.get_or_insert(error.to_string());
                } else {
                    suspend_sent = true;
                }
            }
        }
        // Drain the final buffered receipt even when child exit is observed first.
        if state.child_joined && (!read_open || state.closed || state.provider_closed) {
            break;
        }
        progress.send_if_modified(|previous| {
            if *previous == state {
                false
            } else {
                *previous = state.clone();
                true
            }
        });
        if let Some((input, output)) = connection.as_mut() {
            tokio::select! {
                _ = intent.changed(), if intent.has_changed().is_ok() => {},
                _ = released.changed(), if released.has_changed().is_ok() => {},
                _ = stop.clone().cancelled(), if !stop.requested() => {},
                _ = tick.tick() => { advance_child(&mut *child.lock().await, selected_intent, &mut state).await; },
                _ = heartbeat.tick(), if selected_intent != Intent::Disable => {
                    if let Err(error) = child.lock().await.heartbeat() { state.error.get_or_insert(error.to_string()); }
                },
                result = writer.flush(output), if write_open && !writer.idle() => {
                    if let Err(error) = result { write_open = false; state.error.get_or_insert(error.to_string()); }
                    else if start_pending { start_pending = false; start_written = true; }
                },
                result = reader.read(input), if read_open => {
                    match result {
                        Ok(Frame::Offer(offered)) => {
                            if offered.binding != binding || owner.is_some() || state.network_closed {
                                state.error.get_or_insert("Helper offered another original allocation".into());
                            } else {
                                owner = Some(offered.clone());
                                if allow_start && selected_intent == Intent::Forward && !stop.requested() {
                                    match writer.enqueue(Frame::Start(offered)) {
                                        Ok(()) => start_pending = true,
                                        Err(error) => { state.error.get_or_insert(error.to_string()); },
                                    }
                                }
                            }
                        }
                        Ok(Frame::Status(status)) => {
                            let initial_cleanup = owner.is_none() && matches!(status.phase, Phase::Suspended | Phase::NetworkClosed)
                                && status.owner.binding == binding;
                            if initial_cleanup { owner = Some(status.owner.clone()); }
                            if owner.as_ref() != Some(&status.owner) || status.owner.binding != binding
                                || interface_index.is_some_and(|index| index != status.interface_index) {
                                state.error.get_or_insert("Helper status belongs to another exact owner".into()); read_open = false;
                            } else {
                                interface_index = Some(status.interface_index);
                                match status.phase {
                                    Phase::Active if start_written && !state.suspended && !state.network_closed => {
                                        state.active = true;
                                        if selected_intent == Intent::Forward { admission.store(true, Ordering::Release); }
                                    },
                                    Phase::Suspended if !state.network_closed => {
                                        state.suspended = true; selected_intent = selected_intent.max(Intent::Suspend);
                                        admission.store(false, Ordering::Release);
                                    },
                                    Phase::NetworkClosed => {
                                        state.network_closed = true; selected_intent = selected_intent.max(Intent::Suspend);
                                        admission.store(false, Ordering::Release);
                                    },
                                    Phase::Closed if state.network_closed => { state.closed = true; },
                                    _ => { state.error.get_or_insert("Invalid helper packet phase transition".into()); },
                                }
                            }
                        }
                        Ok(Frame::Packet(packet)) if selected_intent == Intent::Forward && state.active => {
                            if policy.as_ref().is_some_and(|policy| policy.validate(&packet, true).is_ok()) {
                                // IP is best effort: a bounded full consumer queue drops a datagram,
                                // while control/EOF observation continues independently of app demand.
                                match incoming.try_send(packet) {
                                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {},
                                    Err(mpsc::error::TrySendError::Closed(_)) => { selected_intent = Intent::Suspend; },
                                }
                            } else { state.error.get_or_insert("Invalid helper client IP packet".into()); }
                        }
                        Ok(Frame::Packet(_)) if selected_intent != Intent::Forward => {},
                        Ok(_) => { state.error.get_or_insert("Unexpected helper packet message".into()); },
                        Err(error) => { read_open = false; if !state.closed { state.error.get_or_insert(error.to_string()); } },
                    }
                },
                packet = outgoing.recv(), if selected_intent == Intent::Forward && state.active && write_open && writer.idle() => {
                    match packet {
                        Some(packet) => { if let Err(error) = writer.enqueue(Frame::Packet(packet)) { state.error.get_or_insert(error.to_string()); } },
                        None => selected_intent = Intent::Suspend,
                    }
                },
            }
        } else {
            tokio::select! {
                _ = intent.changed(), if intent.has_changed().is_ok() => {},
                _ = released.changed(), if released.has_changed().is_ok() => {},
                _ = tick.tick() => { advance_child(&mut *child.lock().await, selected_intent, &mut state).await; },
                _ = heartbeat.tick(), if selected_intent != Intent::Disable => { let _ = child.lock().await.heartbeat(); },
            }
        }
    }
    admission.store(false, Ordering::Release);
    packet_stopped.send_replace(true);
    progress.send_replace(state.clone());
    Completion { progress: state }
}

async fn advance_child(child: &mut ClientHelperChild, intent: Intent, state: &mut Progress) {
    if intent == Intent::Disable
        && let Err(error) = child.request_disable()
    {
        state.error.get_or_insert(error.to_string());
    }
    if let Err(error) = child.try_progress() {
        state.error.get_or_insert(error.to_string());
    }
    match child.wait_until(Instant::now()).await {
        Ok(ChildWait::Exited(status)) => {
            state.child_joined = true;
            state.child_success = status.success();
            if !status.success() {
                state
                    .error
                    .get_or_insert_with(|| format!("Original helper child exited with {status}"));
            }
        }
        Ok(ChildWait::Pending { .. }) => {}
        Err(error) => {
            state.error.get_or_insert(error.to_string());
        }
    }
}

fn accept_provider_closure(
    state: &mut Progress,
    proof: &ReleasedUnderlayProof,
    binding: &LeaseBinding,
) {
    if proof.valid_for(binding) {
        state.provider_closed = true;
    }
}
fn network_closure_observed(state: &Progress) -> bool {
    state.network_closed || state.provider_closed
}
fn completed_route(state: &Progress, frontend_joined: bool) -> Option<RouteClosure> {
    if !frontend_joined
        || !state.child_joined
        || !network_closure_observed(state)
        || !(state.closed || state.provider_closed)
    {
        return None;
    }
    Some(RouteClosure {
        packets_stopped: true,
        workers_joined: true,
        tun_closed: true,
        routes_restored: true,
        dns_restored: true,
    })
}

#[cfg(test)]
#[path = "client-provider-closure-tests.rs"]
mod provider_closure_tests;
