//! Actual helper TUN/GUI packet owner. Only a sealed, prepared allocation can enable its TUN.
#![forbid(unsafe_code)]
use crate::client_packet_protocol::{
    Frame, FrameReader, FrameWriter, PacketBinding, PacketPolicy, Phase, Status, invalid,
};
use crate::route_executor::allocation::{
    AllocatedClientPolicy, NetworkClosure, PreparedClientPolicy, ReleasedClientAllocation,
    SuspendedClientPolicy,
};
use crate::underlay_wire::LeaseBinding;
use std::io;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{
    UnixStream,
    unix::{OwnedReadHalf, OwnedWriteHalf},
};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout_at};

/// Noncloneable, non-deserializable proof minted only after the actual actor enables the exact TUN.
pub struct PacketReadiness {
    owner: PacketBinding,
    interface_index: u32,
    live: watch::Receiver<bool>,
    stopped: watch::Receiver<bool>,
}
impl PacketReadiness {
    pub(crate) fn matches(
        &self,
        binding: &LeaseBinding,
        allocation_id: [u8; 16],
        interface_index: u32,
    ) -> bool {
        self.owner.binding == *binding
            && self.owner.allocation_id == allocation_id
            && self.interface_index == interface_index
            && *self.live.borrow()
            && self.live.has_changed().is_ok()
            && !*self.stopped.borrow()
            && self.stopped.has_changed().is_ok()
    }
}
/// Joining this exact worker releases all packet-side Arc<TUN> and prepared-token references.
/// It proves neither route cleanup nor underlay release.
pub struct PacketClosure {
    owner: PacketBinding,
    interface_index: u32,
    error: Option<String>,
}
impl PacketClosure {
    pub fn owner(&self) -> &PacketBinding {
        &self.owner
    }
    pub fn interface_index(&self) -> u32 {
        self.interface_index
    }
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
}
struct Connection {
    input: OwnedReadHalf,
    output: OwnedWriteHalf,
    reader: FrameReader,
    writer: FrameWriter,
}
/// Created once by the authenticated bootstrap receiver. Consuming this value is the only
/// packet-start path; it cannot be reconstructed from a stopped worker or a caller boolean.
pub struct UnstartedPacketTransport {
    stream: StdUnixStream,
}
impl UnstartedPacketTransport {
    pub(crate) fn from_authenticated_bootstrap(stream: StdUnixStream) -> Self {
        Self { stream }
    }
}
#[must_use = "retain the original unstarted transport and settle the actual allocation"]
pub struct PacketStartFailure {
    pub error: io::Error,
    pub transport: UnstartedPacketTransport,
}

fn open_connection(stream: &StdUnixStream) -> io::Result<Connection> {
    stream.set_nonblocking(true)?;
    // Registration consumes its argument even on failure. Keep the original endpoint owned
    // until successful registration, so an error never discards the only cleanup channel.
    let (input, output) = UnixStream::from_std(stream.try_clone()?)?.into_split();
    Ok(Connection {
        input,
        output,
        reader: FrameReader::default(),
        writer: FrameWriter::default(),
    })
}

#[must_use = "retain through actual network and terminal release receipts"]
pub struct PrePacketReporter {
    transport: UnstartedPacketTransport,
    connection: Option<Connection>,
    owner: Option<PacketBinding>,
    network_receipt_seen: bool,
    pending: Option<Phase>,
    sent: Option<Phase>,
}
impl PrePacketReporter {
    pub fn new(transport: UnstartedPacketTransport) -> Self {
        Self {
            transport,
            connection: None,
            owner: None,
            network_receipt_seen: false,
            pending: None,
            sent: None,
        }
    }
    pub async fn publish_network_closed(
        &mut self,
        receipt: &NetworkClosure,
        deadline: Instant,
    ) -> io::Result<bool> {
        let owner = PacketBinding {
            binding: receipt.offer().binding.clone(),
            allocation_id: receipt.offer().allocation_id,
        };
        self.bind(owner)?;
        self.network_receipt_seen = true;
        self.publish(Phase::NetworkClosed, deadline).await
    }
    pub async fn publish_closed(
        &mut self,
        receipt: &ReleasedClientAllocation,
        deadline: Instant,
    ) -> io::Result<bool> {
        if !self.network_receipt_seen {
            return Err(invalid("Actual original network closure is required first"));
        }
        self.bind(PacketBinding {
            binding: receipt.binding().clone(),
            allocation_id: receipt.allocation_id(),
        })?;
        self.publish(Phase::Closed, deadline).await
    }
    fn bind(&mut self, owner: PacketBinding) -> io::Result<()> {
        if self
            .owner
            .as_ref()
            .is_some_and(|original| original != &owner)
        {
            return Err(invalid(
                "Pre-packet cleanup receipt belongs to another allocation",
            ));
        }
        self.owner = Some(owner);
        Ok(())
    }
    async fn publish(&mut self, phase: Phase, deadline: Instant) -> io::Result<bool> {
        if self.sent == Some(phase) {
            return Ok(true);
        }
        if self.connection.is_none() {
            self.connection = Some(open_connection(&self.transport.stream)?);
        }
        let connection = self
            .connection
            .as_mut()
            .expect("original reporter connection retained");
        if !connection.writer.idle() {
            match timeout_at(deadline, connection.writer.flush(&mut connection.output)).await {
                Ok(result) => result?,
                Err(_) => return Ok(false),
            }
            self.sent = self.pending.take();
        }
        if self.sent == Some(phase) {
            return Ok(true);
        }
        connection.writer.enqueue(Frame::Status(Status {
            owner: self
                .owner
                .clone()
                .ok_or_else(|| invalid("No actual allocation receipt"))?,
            interface_index: 0,
            phase,
        }))?;
        self.pending = Some(phase);
        match timeout_at(deadline, connection.writer.flush(&mut connection.output)).await {
            Ok(result) => {
                result?;
                self.pending = None;
                self.sent = Some(phase);
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    }
}
struct Joined {
    connection: Connection,
    error: Option<String>,
}
struct ReadyGuard(watch::Sender<bool>);
impl Drop for ReadyGuard {
    fn drop(&mut self) {
        self.0.send_replace(false);
    }
}

#[must_use = "stop and join the original packet owner before closing the allocation"]
pub struct HelperPacketOwner {
    owner: PacketBinding,
    interface_index: u32,
    stop: watch::Sender<bool>,
    live: watch::Receiver<bool>,
    activate: mpsc::Sender<()>,
    task: Option<JoinHandle<Joined>>,
    connection: Option<Connection>,
    closure: Option<PacketClosure>,
    join_error: Option<String>,
    readiness_issued: bool,
    status_pending: Option<Phase>,
    status_sent: Option<Phase>,
}
impl HelperPacketOwner {
    pub fn start(
        transport: UnstartedPacketTransport,
        prepared: PreparedClientPolicy,
    ) -> Result<Self, PacketStartFailure> {
        let setup = || -> io::Result<_> {
            prepared.validate_current().map_err(io::Error::other)?;
            let policy = PacketPolicy::new(prepared.configuration().clone())?;
            let interface_index = prepared.device().if_index()?;
            let owner = PacketBinding {
                binding: prepared.offer().binding.clone(),
                allocation_id: prepared.offer().allocation_id,
            };
            Ok((
                policy,
                interface_index,
                owner,
                open_connection(&transport.stream)?,
            ))
        };
        let (policy, interface_index, owner, connection) = match setup() {
            Ok(parts) => parts,
            Err(error) => return Err(PacketStartFailure { error, transport }),
        };
        let (stop, stopped) = watch::channel(false);
        let (live_tx, live) = watch::channel(false);
        let (activate, activated) = mpsc::channel(1);
        let bound = owner.clone();
        let task = tokio::spawn(async move {
            let mut connection = connection;
            let ready = ReadyGuard(live_tx);
            let signals = PumpSignals {
                stop: stopped,
                activate: activated,
                ready: &ready,
            };
            let result = pump(
                &mut connection,
                prepared,
                policy,
                bound,
                interface_index,
                signals,
            )
            .await;
            drop(ready);
            Joined {
                connection,
                error: result.err().map(|e| e.to_string()),
            }
        });
        Ok(Self {
            owner,
            interface_index,
            stop,
            live,
            activate,
            task: Some(task),
            connection: None,
            closure: None,
            join_error: None,
            readiness_issued: false,
            status_pending: None,
            status_sent: None,
        })
    }
    /// Cancellation retains this owner's original task. Failure still requires wait_stopped().
    pub async fn wait_ready(&mut self) -> io::Result<PacketReadiness> {
        if self.readiness_issued {
            return Err(invalid("Packet readiness was already issued"));
        }
        loop {
            if *self.live.borrow() && self.live.has_changed().is_ok() {
                self.readiness_issued = true;
                return Ok(PacketReadiness {
                    owner: self.owner.clone(),
                    interface_index: self.interface_index,
                    live: self.live.clone(),
                    stopped: self.stop.subscribe(),
                });
            }
            if self.is_finished() || self.live.changed().await.is_err() {
                return Err(invalid("Original packet actor stopped before readiness"));
            }
        }
    }
    /// Dispatcher calls only after joining the actual PolicyInstalled route operation.
    pub fn publish_active(&self) -> io::Result<()> {
        if !self.readiness_issued
            || *self.stop.borrow()
            || !*self.live.borrow()
            || self.live.has_changed().is_err()
        {
            return Err(invalid("Original packet actor is not ready"));
        }
        self.activate
            .try_send(())
            .map_err(|_| invalid("Packet activation is pending or closed"))
    }
    pub fn stop_packets(&self) {
        self.stop.send_replace(true);
    }
    pub fn is_finished(&self) -> bool {
        self.task.as_ref().is_none_or(JoinHandle::is_finished)
    }
    pub async fn wait_stopped(&mut self) -> io::Result<&PacketClosure> {
        if let Some(task) = self.task.as_mut() {
            let result = task.await;
            self.task.take();
            match result {
                Ok(joined) => {
                    self.connection = Some(joined.connection);
                    self.closure = Some(PacketClosure {
                        owner: self.owner.clone(),
                        interface_index: self.interface_index,
                        error: joined.error,
                    });
                }
                Err(error) => {
                    let error = error.to_string();
                    self.join_error = Some(error.clone());
                    // JoinError is a failed operation, but the task and its TUN references have
                    // actually been joined/dropped. Preserve failure while allowing owned cleanup.
                    self.closure = Some(PacketClosure {
                        owner: self.owner.clone(),
                        interface_index: self.interface_index,
                        error: Some(error),
                    });
                }
            }
        }
        self.closure.as_ref().ok_or_else(|| {
            io::Error::other(
                self.join_error
                    .clone()
                    .unwrap_or_else(|| "Packet join unavailable".into()),
            )
        })
    }
    pub async fn publish_suspended(
        &mut self,
        receipt: &SuspendedClientPolicy,
        deadline: Instant,
    ) -> io::Result<bool> {
        receipt.validate_current().map_err(io::Error::other)?;
        let closure = self.closure.as_ref().ok_or_else(|| {
            invalid("Join the original packet worker before publishing suspension")
        })?;
        if !same_allocation(closure.owner(), receipt.offer())
            || closure.interface_index != self.interface_index
        {
            return Err(invalid(
                "Suspension does not belong to this joined packet allocation",
            ));
        }
        self.publish(Phase::Suspended, deadline).await
    }
    pub async fn publish_network_closed(
        &mut self,
        receipt: &NetworkClosure,
        deadline: Instant,
    ) -> io::Result<bool> {
        if receipt.offer().binding != self.owner.binding
            || receipt.offer().allocation_id != self.owner.allocation_id
        {
            return Err(invalid("Network closure belongs to another allocation"));
        }
        self.publish(Phase::NetworkClosed, deadline).await
    }
    pub async fn publish_closed(
        &mut self,
        receipt: &ReleasedClientAllocation,
        deadline: Instant,
    ) -> io::Result<bool> {
        if receipt.binding() != &self.owner.binding
            || receipt.allocation_id() != self.owner.allocation_id
        {
            return Err(invalid("Terminal release belongs to another allocation"));
        }
        self.publish(Phase::Closed, deadline).await
    }
    async fn publish(&mut self, phase: Phase, deadline: Instant) -> io::Result<bool> {
        if self.closure.is_none() {
            return Err(invalid(
                "Join the original packet worker before publishing closure",
            ));
        }
        if self.status_sent == Some(phase) {
            return Ok(true);
        }
        let connection = self
            .connection
            .as_mut()
            .ok_or_else(|| invalid("Original packet connection is unavailable"))?;
        // A timed-out earlier status or IP write must finish before the next status can be queued.
        if !connection.writer.idle() {
            match timeout_at(deadline, connection.writer.flush(&mut connection.output)).await {
                Ok(result) => result?,
                Err(_) => return Ok(false),
            }
            if let Some(previous) = self.status_pending.take() {
                self.status_sent = Some(previous);
            }
        }
        if self.status_sent == Some(phase) {
            return Ok(true);
        }
        connection.writer.enqueue(Frame::Status(Status {
            owner: self.owner.clone(),
            interface_index: self.interface_index,
            phase,
        }))?;
        self.status_pending = Some(phase);
        match timeout_at(deadline, connection.writer.flush(&mut connection.output)).await {
            Ok(result) => {
                result?;
                self.status_pending = None;
                self.status_sent = Some(phase);
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    }
}

fn same_allocation(owner: &PacketBinding, offer: &AllocatedClientPolicy) -> bool {
    owner.binding == offer.binding && owner.allocation_id == offer.allocation_id
}

/// Lifecycle channels for the original packet task; readiness remains borrowed
/// from the guard that is dropped only after that task's pump returns.
struct PumpSignals<'a> {
    stop: watch::Receiver<bool>,
    activate: mpsc::Receiver<()>,
    ready: &'a ReadyGuard,
}

async fn pump(
    connection: &mut Connection,
    prepared: PreparedClientPolicy,
    policy: PacketPolicy,
    owner: PacketBinding,
    interface_index: u32,
    signals: PumpSignals<'_>,
) -> io::Result<()> {
    let PumpSignals {
        mut stop,
        mut activate,
        ready,
    } = signals;
    let device = Arc::clone(prepared.device());
    let mut permission = prepared.revocation();
    let mut runtime = prepared.runtime_watch();
    if *stop.borrow() || stop.has_changed().is_err() {
        return Ok(());
    }
    prepared.validate_current().map_err(io::Error::other)?;
    connection.writer.enqueue(Frame::Offer(owner.clone()))?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut offered = false;
    let mut health = tokio::time::interval(Duration::from_millis(20));
    health.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if *stop.borrow() || stop.has_changed().is_err() {
            return Ok(());
        }
        prepared.validate_liveness().map_err(io::Error::other)?;
        tokio::select! {
            _ = stop.changed() => {},
            _ = permission.changed() => { prepared.validate_liveness().map_err(io::Error::other)?; },
            _ = runtime.changed() => { prepared.validate_liveness().map_err(io::Error::other)?; },
            _ = health.tick() => { prepared.validate_current().map_err(io::Error::other)?; },
            _ = tokio::time::sleep_until(deadline) => return Err(io::Error::new(io::ErrorKind::TimedOut, "Original frontend Start was not received")),
            result = connection.writer.flush(&mut connection.output), if !offered => { result?; offered = true; },
            result = connection.reader.read(&mut connection.input), if offered => {
                match result? {
                    Frame::Start(received) if received == owner => break,
                    Frame::Suspend => return Ok(()),
                    _ => return Err(invalid("Original frontend did not accept this exact packet allocation")),
                }
            },
        }
    }
    if *stop.borrow() || stop.has_changed().is_err() {
        return Ok(());
    }
    prepared
        .enable_owned_link(&stop)
        .await
        .map_err(io::Error::other)?;
    let name = device.name()?;
    let flags = std::fs::read_to_string(format!("/sys/class/net/{name}/flags"))?;
    let flags =
        u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16).map_err(io::Error::other)?;
    if flags & 1 == 0 || device.if_index()? != interface_index {
        return Err(invalid("Original client TUN was not enabled"));
    }
    prepared.validate_current().map_err(io::Error::other)?;
    ready.0.send_replace(true);
    let mut active = false;
    let mut inbound: Option<Vec<u8>> = None;
    let mut buffer = vec![0; policy.mtu() + 1];
    loop {
        if *stop.borrow() || stop.has_changed().is_err() {
            return Ok(());
        }
        prepared.validate_liveness().map_err(io::Error::other)?;
        tokio::select! {
            _ = stop.changed() => {},
            _ = permission.changed() => { prepared.validate_liveness().map_err(io::Error::other)?; },
            _ = runtime.changed() => { prepared.validate_liveness().map_err(io::Error::other)?; },
            _ = health.tick() => { prepared.validate_current().map_err(io::Error::other)?; },
            activated = activate.recv(), if !active && connection.writer.idle() => {
                if activated.is_none() { return Err(invalid("Original activation owner closed")); }
                prepared.validate_current().map_err(io::Error::other)?;
                connection.writer.enqueue(Frame::Status(Status { owner: owner.clone(), interface_index, phase: Phase::Active }))?;
                active = true;
            },
            result = connection.writer.flush(&mut connection.output), if !connection.writer.idle() => { result?; },
            result = connection.reader.read(&mut connection.input), if inbound.is_none() => {
                match result? {
                    Frame::Suspend => return Ok(()),
                    Frame::Packet(packet) if active => { policy.validate(&packet, false)?; inbound = Some(packet); },
                    _ => return Err(invalid("Unexpected GUI packet message")),
                }
            },
            result = async { device.send(inbound.as_deref().expect("guarded packet")).await }, if inbound.is_some() => {
                let written = result?;
                if written != inbound.as_ref().expect("guarded packet").len() { return Err(invalid("Partial TUN datagram write")); }
                inbound = None;
            },
            result = device.recv(&mut buffer), if active && connection.writer.idle() => {
                let length = result?;
                // Invalid local datagrams are dropped; they never enter the privileged peer stream.
                if policy.validate(&buffer[..length], true).is_ok() {
                    connection.writer.enqueue(Frame::Packet(buffer[..length].to_vec()))?;
                }
            },
        }
    }
}

#[cfg(test)]
#[path = "helper_packet_binding_tests.rs"]
mod binding_tests;
