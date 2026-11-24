//! Native adapter prerequisites only. No helper, descriptor or route is activated.
use super::*;
use std::net::Ipv4Addr;
use tokio::sync::Notify;
#[cfg(all(target_os = "linux", feature = "linux-vpn"))]
#[path = "subnet_native_linux.rs"]
mod linux;
#[cfg(all(target_os = "linux", feature = "linux-vpn"))]
pub use linux::{
    DeviceSubnetConsumerHandle, DeviceSubnetConsumerPhase, DeviceSubnetConsumerSnapshot,
};

#[cfg(all(test, target_os = "linux", feature = "linux-vpn"))]
pub(super) async fn test_stop_while_original_state_is_held(
    prepared: DeviceSubnetNativePrepared,
    service: &CenteralService,
) -> Result<()> {
    linux::stop_while_original_state_is_held(prepared, service).await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceSubnetNativeRole {
    Consumer,
    Router,
}
/// Comparison data from the original lease, never native authority or readiness.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeviceSubnetNativePlan {
    pub role: DeviceSubnetNativeRole,
    pub account: String,
    pub local_device: String,
    pub remote_device: String,
    pub provider_instance: String,
    pub session: String,
    pub generation: u64,
    pub local_address: Ipv4Addr,
    pub consumer_address: Ipv4Addr,
    pub prefix: Ipv4Prefix,
    pub mtu: u16,
    pub grant_revision: u64,
    pub publication_revision: u64,
    pub expires_at_ms: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeviceSubnetNativeWrite {
    pub id: u64,
    pub bytes: Vec<u8>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceSubnetWriteOutcome {
    Written,
    NotAttempted,
}
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DeviceSubnetNativeStatus {
    pub stopping: bool,
    pub writer_joined: bool,
    pub abandoned_before_start: bool,
    pub pending_write: bool,
    pub written: u64,
    pub not_attempted: u64,
    pub unknown_delivery: u64,
    pub transit: DeviceSubnetTransit,
}
struct Pending<G> {
    write: DeviceSubnetNativeWrite,
    _guard: G,
}
// The generic guard is a small test seam; production always retains the actual Packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Prepared,
    Active,
    Joined,
    Abandoned,
}

struct Ledger<G> {
    sequence: u64,
    pending: Option<Pending<G>>,
    last: Option<(u64, DeviceSubnetWriteOutcome)>,
    phase: Phase,
    written: u64,
    not_attempted: u64,
    unknown: u64,
}
impl<G> Default for Ledger<G> {
    fn default() -> Self {
        Self {
            sequence: 0,
            pending: None,
            last: None,
            phase: Phase::Prepared,
            written: 0,
            not_attempted: 0,
            unknown: 0,
        }
    }
}
impl<G> Ledger<G> {
    fn activate(&mut self) -> Result<()> {
        if self.phase != Phase::Prepared {
            return Err("Original native preparation consumed".into());
        }
        self.phase = Phase::Active;
        Ok(())
    }
    fn abandon_prepared(&mut self) {
        if self.phase == Phase::Prepared {
            self.phase = Phase::Abandoned;
        }
    }
    fn settled(&self) -> bool {
        matches!(self.phase, Phase::Joined | Phase::Abandoned)
    }

    fn insert(&mut self, bytes: Vec<u8>, guard: G) -> Result<DeviceSubnetNativeWrite> {
        if self.phase != Phase::Active || self.pending.is_some() {
            return Err("Original subnet write is still owned or joined".into());
        }
        let id = self
            .sequence
            .checked_add(1)
            .filter(|id| *id <= i64::MAX as u64)
            .ok_or("Subnet native write sequence exhausted")?;
        let write = DeviceSubnetNativeWrite { id, bytes };
        self.sequence = id;
        self.pending = Some(Pending {
            write: write.clone(),
            _guard: guard,
        });
        Ok(write)
    }
    fn settle(&mut self, id: u64, outcome: DeviceSubnetWriteOutcome) -> Result<()> {
        if self.last == Some((id, outcome)) {
            return Ok(());
        }
        if self.phase != Phase::Active || self.pending.as_ref().is_none_or(|p| p.write.id != id) {
            return Err("Original subnet native write is not pending".into());
        }
        self.pending.take();
        match outcome {
            DeviceSubnetWriteOutcome::Written => self.written += 1,
            DeviceSubnetWriteOutcome::NotAttempted => self.not_attempted += 1,
        }
        self.last = Some((id, outcome));
        Ok(())
    }
    fn joined(&mut self) -> Result<()> {
        if self.phase == Phase::Joined {
            return Ok(());
        }
        if self.phase != Phase::Active {
            return Err("Original native writer was not activated".into());
        }
        if self.pending.take().is_some() {
            self.unknown += 1;
        }
        self.phase = Phase::Joined;
        Ok(())
    }
}
/// Retained by the original enrollment even if the public adapter handle is dropped.
pub(super) struct Writer {
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    consumer: Mutex<Option<Arc<linux::Consumer>>>,
    io: AsyncMutex<()>,
    ledger: Mutex<Ledger<DeviceSubnetPacket>>,
    changed: Notify,
}
impl Writer {
    fn new() -> Self {
        Self {
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            consumer: Mutex::new(None),
            io: AsyncMutex::new(()),
            ledger: Mutex::new(Ledger::default()),
            changed: Notify::new(),
        }
    }
    pub(super) fn settled(&self) -> bool {
        #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
        if !self
            .consumer
            .lock()
            .is_ok_and(|owner| owner.as_ref().is_none_or(|owner| owner.settled()))
        {
            return false;
        }
        self.ledger.lock().is_ok_and(|ledger| ledger.settled())
    }
    pub(super) fn abandon_prepared(&self) {
        #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
        if let Ok(owner) = self.consumer.lock()
            && let Some(owner) = owner.as_ref()
        {
            owner.request_stop();
        }
        if let Ok(mut ledger) = self.ledger.lock() {
            ledger.abandon_prepared();
        }
        self.changed.notify_waiters();
    }
    pub(super) async fn wait_settled(&self) -> Result<()> {
        #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
        {
            let owner = self
                .consumer
                .lock()
                .map_err(|_| "Subnet consumer owner poisoned")?
                .clone();
            if let Some(owner) = owner {
                owner.join().await?;
            }
        }
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self
                .ledger
                .lock()
                .map_err(|_| "Subnet write ledger poisoned")?
                .settled()
            {
                return Ok(());
            }
            notified.await;
        }
    }
}
struct Original {
    packet: DeviceSubnetPacketLease,
    writer: Arc<Writer>,
    plan: DeviceSubnetNativePlan,
}
/// No native task exists yet. Drop abandons this preparation and closes admission.
/// This capability cannot send, poll or settle native writes.
pub struct DeviceSubnetNativePrepared {
    original: Option<Arc<Original>>,
}
impl Drop for DeviceSubnetNativePrepared {
    fn drop(&mut self) {
        if let Some(original) = &self.original {
            original.packet.request_stop();
            original.writer.abandon_prepared();
        }
    }
}
/// Data capability for one original writer. Drop closes admission, never settles I/O.
pub struct DeviceSubnetNativeLease {
    original: Arc<Original>,
}
impl Drop for DeviceSubnetNativeLease {
    fn drop(&mut self) {
        self.original.packet.request_stop();
    }
}
/// Retain this exact capability outside the writer task before creating any OS resource.
/// It survives loss of the data handle and is the only native join/cleanup capability.
/// Dropping both active handles cannot prove cleanup; the enrollment keeps that debt.
pub struct DeviceSubnetNativeCleanup {
    original: Arc<Original>,
}
impl Drop for DeviceSubnetNativeCleanup {
    fn drop(&mut self) {
        self.original.packet.request_stop();
    }
}
impl DeviceSubnetNativePrepared {
    pub fn plan(&self) -> &DeviceSubnetNativePlan {
        &self.original.as_ref().expect("owned preparation").plan
    }
    pub fn request_stop(&self) {
        self.original
            .as_ref()
            .expect("owned preparation")
            .packet
            .request_stop();
    }
    /// Retain the returned cleanup capability in the task owner before OS/task creation.
    /// Cancellation during validation leaves this Prepared capability safely droppable.
    pub async fn activate(
        mut self,
    ) -> Result<(DeviceSubnetNativeLease, DeviceSubnetNativeCleanup)> {
        let original = self
            .original
            .as_ref()
            .ok_or("Original native preparation consumed")?;
        original.packet.validate_current().await?;
        {
            let mut ledger = original
                .writer
                .ledger
                .lock()
                .map_err(|_| "Subnet write ledger poisoned")?;
            if original.packet.peer.gate.closed() {
                return Err("Original subnet admission stopped".into());
            }
            ledger.activate()?;
        }
        // No await between activation and delivery of both original capabilities.
        let original = self.original.take().expect("validated preparation");
        Ok((
            DeviceSubnetNativeLease {
                original: original.clone(),
            },
            DeviceSubnetNativeCleanup { original },
        ))
    }
}
impl DeviceSubnetPacketLease {
    /// A fresh observation of current, negotiated authority. It is not an OS route pin.
    pub async fn validate_current(&self) -> Result<()> {
        let result = async {
            let service = self.controller.service(false)?;
            let state = service.state.lock().await;
            let slot = service
                .mesh
                .inner
                .lock()
                .map_err(|_| "Mesh slot poisoned")?;
            live(service, &state, &slot, &self.peer)?;
            let machine = self
                .peer
                .machine
                .lock()
                .map_err(|_| "Subnet negotiation poisoned")?;
            machine.ready().ok_or("Subnet packet negotiation pending")?;
            Ok(())
        }
        .await;
        if result.is_err() {
            self.request_stop();
        }
        result
    }
    /// Obtain comparison data from the actual retained enrollment, never caller JSON.
    pub async fn native_plan(&self) -> Result<DeviceSubnetNativePlan> {
        self.validate_current().await?;
        plan(&self.peer.reviewed)
    }
    /// Consume the packet lease; no second direct packet consumer remains in this API.
    pub async fn into_native_writer(self) -> Result<DeviceSubnetNativePrepared> {
        let plan = self.native_plan().await?;
        let writer = Arc::new(Writer::new());
        {
            let mut owned = self
                .peer
                .native_writer
                .lock()
                .map_err(|_| "Subnet native owner poisoned")?;
            if owned.is_some() || self.peer.gate.closed() {
                return Err("Original subnet native writer already owned or stopping".into());
            }
            *owned = Some(writer.clone());
        }
        Ok(DeviceSubnetNativePrepared {
            original: Some(Arc::new(Original {
                packet: self,
                writer,
                plan,
            })),
        })
    }
}
fn plan(reviewed: &Reviewed) -> Result<DeviceSubnetNativePlan> {
    let b = &reviewed.binding;
    let t = &reviewed.terms;
    let local_address = b
        .book
        .as_ref()
        .ok_or("Original address book absent")?
        .address(b.local)
        .map_err(|_| "Original local subnet packet address absent")?;
    Ok(DeviceSubnetNativePlan {
        role: if reviewed.consumer {
            DeviceSubnetNativeRole::Consumer
        } else {
            DeviceSubnetNativeRole::Router
        },
        account: hex::encode(b.account),
        local_device: hex::encode(b.local),
        remote_device: hex::encode(b.remote),
        provider_instance: b.provider.clone(),
        session: reviewed.session.id.clone(),
        generation: b.generation.ok_or("Original generation absent")?,
        local_address,
        consumer_address: t.consumer_address,
        prefix: t.prefix,
        mtu: codec::MTU as u16,
        grant_revision: t.grant_revision,
        publication_revision: t.publication_revision,
        expires_at_ms: t.expires_at_ms,
    })
}
impl DeviceSubnetNativeLease {
    pub fn plan(&self) -> &DeviceSubnetNativePlan {
        &self.original.plan
    }
    pub fn request_stop(&self) {
        self.original.packet.request_stop();
    }
    /// Revalidate after native preparation and immediately before committing native I/O.
    pub async fn validate_current(&self) -> Result<()> {
        self.original.packet.validate_current().await
    }
    /// Wake on original admission closure without polling or allocating another owner.
    pub async fn wait_stopping(&self) {
        loop {
            let notified = self.original.packet.peer.gate.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.original.packet.peer.gate.closed() {
                return;
            }
            notified.await;
        }
    }
    /// Wait without polling until actual packet arrival or original admission closure.
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    async fn wait_packet(&self) {
        loop {
            let notified = self.original.packet.peer.gate.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.original.packet.peer.gate.closed()
                || self
                    .original
                    .packet
                    .peer
                    .incoming
                    .lock()
                    .map_or(true, |queue| !queue.is_empty())
            {
                return;
            }
            notified.await;
        }
    }
    /// Only bounded queue admission, never physical peer delivery.
    pub async fn send(&self, bytes: Vec<u8>) -> Result<()> {
        let _io = self.original.writer.io.lock().await;
        self.validate_current().await?;
        self.original.packet.send_packet(bytes).await
    }
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    async fn send_retained(&self, bytes: &[u8]) -> Result<()> {
        let _io = self.original.writer.io.lock().await;
        self.validate_current().await?;
        self.original.packet.send_packet_ref(bytes).await
    }
    /// Repeat a lost poll response with the same ID. Never write that ID twice.
    pub async fn poll(&self) -> Result<Option<DeviceSubnetNativeWrite>> {
        let _io = self.original.writer.io.lock().await;
        self.validate_current().await?;
        {
            let ledger = self
                .original
                .writer
                .ledger
                .lock()
                .map_err(|_| "Subnet write ledger poisoned")?;
            if ledger.phase != Phase::Active {
                return Err("Original subnet writer already joined".into());
            }
            if let Some(pending) = &ledger.pending {
                return Ok(Some(pending.write.clone()));
            }
        }
        let Some(packet) = self.original.packet.receive_packet().await? else {
            return Ok(None);
        };
        let mut ledger = self
            .original
            .writer
            .ledger
            .lock()
            .map_err(|_| "Subnet write ledger poisoned")?;
        if self.original.packet.peer.gate.closed() {
            return Err("Subnet admission closed before native write".into());
        }
        ledger.insert(packet.bytes().to_vec(), packet).map(Some)
    }
    /// Valid after Stop too: actual completed or never-attempted original I/O must settle.
    pub fn settle_write(&self, id: u64, outcome: DeviceSubnetWriteOutcome) -> Result<()> {
        self.original
            .writer
            .ledger
            .lock()
            .map_err(|_| "Subnet write ledger poisoned")?
            .settle(id, outcome)
    }
    pub fn status(&self) -> Result<DeviceSubnetNativeStatus> {
        self.original.status()
    }
}
impl DeviceSubnetNativeCleanup {
    /// Call only after the original native writer joined and its descriptor closed.
    /// A timeout or missing helper reply is not evidence of join. Pending writes become unknown.
    pub async fn writer_joined(&self) -> Result<DeviceSubnetNativeStatus> {
        self.original.packet.request_stop();
        let _io = self.original.writer.io.lock().await;
        self.original
            .writer
            .ledger
            .lock()
            .map_err(|_| "Subnet write ledger poisoned")?
            .joined()?;
        self.original.writer.changed.notify_waiters();
        self.status()
    }
    /// Refuse to wait on a counted Packet still owned by the native writer itself.
    pub async fn stop(&self) -> Result<()> {
        self.original.packet.request_stop();
        if !self.original.writer.settled() {
            return Err("Join the original subnet native writer before draining".into());
        }
        self.original.packet.stop().await
    }
    pub fn status(&self) -> Result<DeviceSubnetNativeStatus> {
        self.original.status()
    }
}
impl Original {
    pub fn status(&self) -> Result<DeviceSubnetNativeStatus> {
        let ledger = self
            .writer
            .ledger
            .lock()
            .map_err(|_| "Subnet write ledger poisoned")?;
        Ok(DeviceSubnetNativeStatus {
            stopping: self.packet.peer.gate.closed(),
            writer_joined: ledger.phase == Phase::Joined,
            abandoned_before_start: ledger.phase == Phase::Abandoned,
            pending_write: ledger.pending.is_some(),
            written: ledger.written,
            not_attempted: ledger.not_attempted,
            unknown_delivery: ledger.unknown,
            transit: DeviceSubnetTransit::Unsupported,
        })
    }
}
#[cfg(test)]
#[path = "subnet_native_tests.rs"]
mod tests;
