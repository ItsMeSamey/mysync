//! Provider-side descriptor operation ownership. A concrete Driver owns exactly
//! one authenticated transport pump; adapters never read the helper socket directly.
#![forbid(unsafe_code)]
use super::underlay_wire::*;
use socket2::{Domain, Protocol, SockRef, Type};
use std::{
    collections::BTreeMap,
    io,
    os::fd::OwnedFd,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::watch;

const MAX_PENDING_DESCRIPTORS: usize = 1024;

/// Implemented by the one retained socket pump, with bounded queues. An error
/// never authorizes replay: the operation remains in the broker ledger. Each
/// DescriptorSend retains its exact byte offset and ancillary-send state.
pub(crate) trait BrokerTransport: Send + Sync {
    fn enqueue_descriptor(
        &self,
        metadata: DescriptorMetadata,
        descriptor: OwnedFd,
    ) -> io::Result<()>;
    fn enqueue_control(&self, packet: ControlPacket) -> io::Result<()>;
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CleanupReceipt {
    pub routes_removed: bool,
    pub dns_removed: bool,
    pub marks_restored: bool,
    pub descriptors_closed: bool,
}
impl CleanupReceipt {
    pub fn helper_complete(self) -> bool {
        self.routes_removed && self.dns_removed && self.marks_restored && self.descriptors_closed
    }
}
struct Operation {
    metadata: DescriptorMetadata,
    descriptor: Mutex<Option<OwnedFd>>,
    state: watch::Sender<DescriptorState>,
    expected_mark: u32,
    transport: Arc<dyn BrokerTransport>,
    revoked: watch::Sender<bool>,
    resolver_retirement_requested: AtomicBool,
    transport_retirement_requested: AtomicBool,
}
#[derive(Clone)]
pub(crate) struct ProtectionOperation {
    inner: Arc<Operation>,
}
impl ProtectionOperation {
    pub fn metadata(&self) -> DescriptorMetadata {
        self.inner.metadata.clone()
    }
    /// Dropping this future or handle does not drop the ledger's descriptor owner.
    pub async fn wait_protected(&self) -> io::Result<()> {
        let mut state = self.inner.state.subscribe();
        let mut revoked = self.inner.revoked.subscribe();
        loop {
            if *revoked.borrow() {
                return Err(io::Error::other("underlay revoked"));
            }
            let current = *state.borrow_and_update();
            match current {
                DescriptorState::Protected => {
                    let descriptor = self
                        .inner
                        .descriptor
                        .lock()
                        .map_err(|_| io::Error::other("descriptor lock poisoned"))?;
                    let descriptor = descriptor
                        .as_ref()
                        .ok_or_else(|| io::Error::other("descriptor retired"))?;
                    match SockRef::from(descriptor).mark() {
                        Ok(mark) if mark == self.inner.expected_mark => return Ok(()),
                        result => {
                            self.inner.revoked.send_replace(true);
                            return Err(result.err().unwrap_or_else(|| {
                                io::Error::other("original socket mark mismatch")
                            }));
                        }
                    }
                }
                DescriptorState::Rejected
                | DescriptorState::Released
                | DescriptorState::CleanupPending => {
                    return Err(io::Error::other("descriptor not protected"));
                }
                _ => {}
            }
            tokio::select! {
                result = state.changed() => result.map_err(|_| io::Error::other("descriptor status closed"))?,
                result = revoked.changed() => result.map_err(|_| io::Error::other("underlay lifetime closed"))?,
            }
        }
    }
    pub fn reconcile(&self) -> io::Result<()> {
        self.inner
            .transport
            .enqueue_control(ControlPacket::QueryDescriptor {
                metadata: self.metadata(),
            })
    }
    /// Called only by the resolver adapter after its owned workers have joined and
    /// every resolver socket reference has been dropped. The broker/helper copies
    /// remain retained until the helper acknowledges Released. Transport marks use Stop.
    pub fn resolver_references_closed(&self) -> io::Result<()> {
        if self.inner.metadata.purpose != SocketPurpose::DisposableDns {
            return Err(io::Error::other(
                "transport descriptor requires route closure",
            ));
        }
        self.inner
            .resolver_retirement_requested
            .store(true, Ordering::SeqCst);
        self.inner
            .descriptor
            .lock()
            .map_err(|_| io::Error::other("descriptor lock poisoned"))?
            .take();
        self.inner
            .transport
            .enqueue_control(ControlPacket::ResolverReferencesClosed {
                metadata: self.metadata(),
            })
    }
    /// Enqueue success alone is not retirement. Keep this handle and await the
    /// actual validated Released receipt; cancellation leaves the same ledger owner.
    pub async fn wait_released(&self) -> io::Result<()> {
        let mut state = self.inner.state.subscribe();
        loop {
            if *state.borrow_and_update() == DescriptorState::Released {
                return Ok(());
            }
            state
                .changed()
                .await
                .map_err(|_| io::Error::other("retirement receipt channel closed"))?;
        }
    }
    pub async fn retire_dns(&self) -> io::Result<()> {
        self.resolver_references_closed()?;
        self.wait_released().await
    }
    /// The runtime adapter calls this only after its actual retired-Arc proof and
    /// dropping its own readback duplicate. The remaining broker/helper FDs close
    /// while marked. No still-live transport may use this path.
    pub async fn retire_transport(&self) -> io::Result<()> {
        if self.inner.metadata.purpose != SocketPurpose::ProviderTransport {
            return Err(io::Error::other("descriptor is not a Provider transport"));
        }
        self.inner
            .transport_retirement_requested
            .store(true, Ordering::SeqCst);
        self.inner
            .descriptor
            .lock()
            .map_err(|_| io::Error::other("descriptor lock poisoned"))?
            .take();
        self.inner
            .transport
            .enqueue_control(ControlPacket::TransportReferencesClosed {
                metadata: self.metadata(),
            })?;
        self.wait_released().await
    }
    /// Driver must first request Stop and receive actual route/DNS closure. The
    /// broker rejects Released until that receipt and original SO_MARK==0 agree.
    pub async fn release_transport(&self) -> io::Result<()> {
        if self.inner.metadata.purpose != SocketPurpose::ProviderTransport {
            return Err(io::Error::other("descriptor is not a Provider transport"));
        }
        self.reconcile()?;
        self.wait_released().await
    }
}
struct Ledger {
    next_sequence: u64,
    operations: BTreeMap<u64, Arc<Operation>>,
    stopping: bool,
}
pub(crate) struct HelperBroker {
    binding: LeaseBinding,
    policy: AllocatedPolicy,
    expected_uid: u32,
    transport: Arc<dyn BrokerTransport>,
    ledger: Mutex<Ledger>,
    revoked: watch::Sender<bool>,
    cleanup: watch::Sender<CleanupReceipt>,
}
impl HelperBroker {
    /// Called once after kernel credential authentication, accepted ticket and one
    /// valid PolicyOffer. The caller owns the pump and joins it during Driver cleanup.
    pub fn new(
        binding: LeaseBinding,
        policy: AllocatedPolicy,
        expected_uid: u32,
        transport: Arc<dyn BrokerTransport>,
    ) -> io::Result<Self> {
        if !binding.is_valid()
            || expected_uid == 0
            || policy.transport_mark == 0
            || policy.route_table == 0
            || policy.rule_priority == 0
        {
            return Err(io::Error::other("invalid authenticated broker binding"));
        }
        let (revoked, _) = watch::channel(false);
        let (cleanup, _) = watch::channel(CleanupReceipt::default());
        Ok(Self {
            binding,
            policy,
            expected_uid,
            transport,
            ledger: Mutex::new(Ledger {
                next_sequence: 1,
                operations: BTreeMap::new(),
                stopping: false,
            }),
            revoked,
            cleanup,
        })
    }
    pub fn revoked(&self) -> watch::Receiver<bool> {
        self.revoked.subscribe()
    }
    pub fn binding(&self) -> &LeaseBinding {
        &self.binding
    }
    /// Fresh checks of original FDs already acknowledged Protected. Pending
    /// publication remains the actual runtime gate's responsibility; this alone
    /// cannot certify complete runtime/resolver coverage.
    pub fn verify_active_marks(&self) -> io::Result<()> {
        let result = (|| {
            if *self.revoked.borrow() {
                return Err(io::Error::other("underlay revoked"));
            }
            let ledger = self
                .ledger
                .lock()
                .map_err(|_| io::Error::other("broker ledger poisoned"))?;
            for operation in ledger.operations.values() {
                if operation
                    .resolver_retirement_requested
                    .load(Ordering::SeqCst)
                    || operation
                        .transport_retirement_requested
                        .load(Ordering::SeqCst)
                {
                    continue;
                }
                match *operation.state.borrow() {
                    DescriptorState::Protected => {
                        let descriptor = operation
                            .descriptor
                            .lock()
                            .map_err(|_| io::Error::other("descriptor lock poisoned"))?;
                        // Close-only retirement publishes its intent before taking
                        // this lock and removing the FD. Recheck the same snapshot
                        // so normal retirement cannot look like a lost active FD.
                        if operation
                            .resolver_retirement_requested
                            .load(Ordering::SeqCst)
                            || operation
                                .transport_retirement_requested
                                .load(Ordering::SeqCst)
                        {
                            continue;
                        }
                        let descriptor = descriptor
                            .as_ref()
                            .ok_or_else(|| io::Error::other("active descriptor missing"))?;
                        if SockRef::from(descriptor).mark()? != self.policy.transport_mark {
                            return Err(io::Error::other("active original socket mark mismatch"));
                        }
                    }
                    DescriptorState::CleanupPending | DescriptorState::Rejected => {
                        return Err(io::Error::other("descriptor protection unresolved"));
                    }
                    _ => {}
                }
            }
            Ok(())
        })();
        if result.is_err() {
            self.revoked.send_replace(true);
        }
        result
    }
    pub fn cleanup_status(&self) -> watch::Receiver<CleanupReceipt> {
        self.cleanup.subscribe()
    }
    pub fn protect(
        &self,
        purpose: SocketPurpose,
        descriptor: OwnedFd,
    ) -> io::Result<ProtectionOperation> {
        let identity = identity(&descriptor, self.expected_uid)?;
        if SockRef::from(&descriptor).mark()? != 0 {
            return Err(io::Error::other("socket already marked"));
        }
        let mut ledger = self
            .ledger
            .lock()
            .map_err(|_| io::Error::other("broker ledger poisoned"))?;
        if ledger.stopping || *self.revoked.borrow() {
            return Err(io::Error::other("broker revoked"));
        }
        if ledger.operations.len() >= MAX_PENDING_DESCRIPTORS {
            return Err(io::Error::other("descriptor ledger full"));
        }
        if ledger
            .operations
            .values()
            .any(|operation| operation.metadata.identity == identity)
        {
            return Err(io::Error::other("socket already has a retained operation"));
        }
        let sequence = ledger.next_sequence;
        let next_sequence = sequence
            .checked_add(1)
            .ok_or_else(|| io::Error::other("descriptor sequence exhausted"))?;
        let duplicate = descriptor.try_clone()?;
        let metadata = DescriptorMetadata {
            binding: self.binding.clone(),
            sequence,
            purpose,
            identity,
        };
        let encoded = serde_json::to_vec(&metadata)
            .map_err(|_| io::Error::other("invalid descriptor metadata"))?;
        if encoded.len() > MAX_DESCRIPTOR_METADATA_BYTES {
            return Err(io::Error::other("descriptor metadata too large"));
        }
        let (state, _) = watch::channel(DescriptorState::Retained);
        let operation = Arc::new(Operation {
            metadata: metadata.clone(),
            descriptor: Mutex::new(Some(descriptor)),
            state,
            expected_mark: self.policy.transport_mark,
            transport: self.transport.clone(),
            revoked: self.revoked.clone(),
            resolver_retirement_requested: AtomicBool::new(false),
            transport_retirement_requested: AtomicBool::new(false),
        });
        // Retain before enqueue: even a queue error may follow uncertain transport dispatch.
        ledger.next_sequence = next_sequence;
        ledger.operations.insert(sequence, operation.clone());
        if self
            .transport
            .enqueue_descriptor(metadata, duplicate)
            .is_err()
        {
            operation
                .state
                .send_replace(DescriptorState::CleanupPending);
            self.revoked.send_replace(true);
        }
        Ok(ProtectionOperation { inner: operation })
    }
    /// Only the authenticated single-reader pump calls this. Never expose this as
    /// SDK input or accept frames from a replacement socket with the same metadata.
    pub fn observe(&self, packet: ControlPacket) -> io::Result<()> {
        match packet {
            ControlPacket::HelperHealthLost { binding, policy } => {
                if binding != self.binding || policy != self.policy {
                    return Err(io::Error::other("helper health binding mismatch"));
                }
                self.revoked.send_replace(true);
                Ok(())
            }
            ControlPacket::DescriptorStatus { metadata, state } => {
                if metadata.binding != self.binding || metadata.sequence == 0 {
                    return Err(io::Error::other("descriptor binding mismatch"));
                }
                let mut ledger = self
                    .ledger
                    .lock()
                    .map_err(|_| io::Error::other("broker ledger poisoned"))?;
                let Some(operation) = ledger.operations.get(&metadata.sequence) else {
                    // Already-retired sequences cannot own another descriptor. Discard
                    // late query replies without applying any state or revoking peers.
                    return if metadata.sequence < ledger.next_sequence {
                        Ok(())
                    } else {
                        Err(io::Error::other("unknown descriptor sequence"))
                    };
                };
                if operation.metadata != metadata {
                    return Err(io::Error::other("descriptor identity mismatch"));
                }
                // A stale response must never revive a released/rejected operation.
                let old = *operation.state.borrow();
                if old == DescriptorState::Protected
                    && !matches!(
                        state,
                        DescriptorState::Protected | DescriptorState::Released
                    )
                {
                    self.revoked.send_replace(true);
                }
                if (old == DescriptorState::Released && old != state)
                    || (old == DescriptorState::Rejected
                        && !matches!(state, DescriptorState::Rejected | DescriptorState::Released))
                {
                    return Err(io::Error::other("terminal descriptor state changed"));
                }
                if state == DescriptorState::Released {
                    match metadata.purpose {
                        SocketPurpose::DisposableDns
                            if !operation
                                .resolver_retirement_requested
                                .load(Ordering::SeqCst) =>
                        {
                            return Err(io::Error::other("resolver references not retired"));
                        }
                        SocketPurpose::ProviderTransport
                            if !operation
                                .transport_retirement_requested
                                .load(Ordering::SeqCst) =>
                        {
                            let receipt = *self.cleanup.borrow();
                            if !ledger.stopping || !receipt.routes_removed || !receipt.dns_removed {
                                return Err(io::Error::other(
                                    "transport release precedes route/DNS closure",
                                ));
                            }
                            let descriptor = operation
                                .descriptor
                                .lock()
                                .map_err(|_| io::Error::other("descriptor lock poisoned"))?;
                            let descriptor = descriptor
                                .as_ref()
                                .ok_or_else(|| io::Error::other("transport descriptor missing"))?;
                            if SockRef::from(descriptor).mark()? != 0 {
                                return Err(io::Error::other(
                                    "transport original mark not restored",
                                ));
                            }
                        }
                        _ => {}
                    }
                    operation
                        .descriptor
                        .lock()
                        .map_err(|_| io::Error::other("descriptor lock poisoned"))?
                        .take();
                    operation.state.send_replace(state);
                    ledger.operations.remove(&metadata.sequence);
                } else {
                    operation.state.send_replace(state);
                }
                Ok(())
            }
            ControlPacket::CleanupStatus {
                binding,
                routes_removed,
                dns_removed,
                marks_restored,
                descriptors_closed,
            } => {
                if binding != self.binding {
                    return Err(io::Error::other("cleanup binding mismatch"));
                }
                self.cleanup.send_replace(CleanupReceipt {
                    routes_removed,
                    dns_removed,
                    marks_restored,
                    descriptors_closed,
                });
                Ok(())
            }
            _ => Err(io::Error::other("unexpected helper packet")),
        }
    }
    pub fn request_stop(&self) -> io::Result<()> {
        self.revoked.send_replace(true);
        self.ledger
            .lock()
            .map_err(|_| io::Error::other("broker ledger poisoned"))?
            .stopping = true;
        self.transport.enqueue_control(ControlPacket::Stop {
            binding: self.binding.clone(),
        })
    }
    pub fn all_operations_released(&self) -> io::Result<bool> {
        Ok(self
            .ledger
            .lock()
            .map_err(|_| io::Error::other("broker ledger poisoned"))?
            .operations
            .is_empty())
    }
}

fn identity(descriptor: &OwnedFd, expected_uid: u32) -> io::Result<SocketIdentity> {
    let stat = rustix::fs::fstat(descriptor)?;
    if stat.st_uid != expected_uid {
        return Err(io::Error::other("socket owner mismatch"));
    }
    let socket = SockRef::from(descriptor);
    let kind = match (socket.domain()?, socket.r#type()?, socket.protocol()?) {
        (Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)) => SocketKind::UdpV4,
        (Domain::IPV6, Type::DGRAM, Some(Protocol::UDP)) => SocketKind::UdpV6,
        (Domain::IPV4, Type::STREAM, Some(Protocol::TCP)) => SocketKind::TcpV4,
        (Domain::IPV6, Type::STREAM, Some(Protocol::TCP)) => SocketKind::TcpV6,
        _ => return Err(io::Error::other("descriptor is not an IP socket")),
    };
    Ok(SocketIdentity {
        device: stat.st_dev,
        inode: stat.st_ino,
        kind,
    })
}
