//! Bounded retained writes. Packet delivery and ownership closure are distinct.
use super::spec::{MAX_PENDING, MeshLeaseSpec, PeerBinding, Result};
use std::collections::{BTreeMap, VecDeque};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WriteOutcome {
    Written {
        bytes: usize,
    },
    Failed(String),
    /// Original peer writer is quiesced or helper exited; no successful write ACK was observed.
    DeliveryUnknown,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WriteAck {
    pub binding: PeerBinding,
    pub id: u64,
    pub outcome: WriteOutcome,
}
struct Pending<G> {
    bytes: Vec<u8>,
    _counted_owner: G,
}
/// Must be retained in the Provider's existing retirement owner before packet admission.
/// Dropping a caller's wait does not own or remove a pending entry.
pub(crate) struct Writes<G> {
    spec: MeshLeaseSpec,
    next: u64,
    stopped: bool,
    pending: BTreeMap<u64, Pending<G>>,
    receipts: VecDeque<WriteAck>,
}
impl<G> Writes<G> {
    pub(crate) fn new(spec: MeshLeaseSpec) -> Self {
        Self {
            spec,
            next: 1,
            stopped: false,
            pending: BTreeMap::new(),
            receipts: VecDeque::new(),
        }
    }
    pub(super) fn spec(&self) -> &MeshLeaseSpec {
        &self.spec
    }
    pub(super) fn cutoff(&self) -> u64 {
        self.next - 1
    }
    pub(super) fn occupied(&self) -> usize {
        self.pending.len() + self.receipts.len()
    }
    /// Returns ownership unchanged on rejection. Live Provider admission precedes this call.
    pub(crate) fn admit(
        &mut self,
        bytes: Vec<u8>,
        owner: G,
    ) -> std::result::Result<u64, (String, G)> {
        if self.stopped || self.pending.len() + self.receipts.len() >= MAX_PENDING {
            return Err(("mesh writer stopped or bounded queue full".into(), owner));
        }
        if let Err(error) = self.spec.packet(&bytes, true) {
            return Err((error, owner));
        }
        let Some(next) = self.next.checked_add(1) else {
            self.stopped = true;
            return Err(("mesh write ID exhausted".into(), owner));
        };
        let id = self.next;
        self.next = next;
        self.pending.insert(
            id,
            Pending {
                bytes,
                _counted_owner: owner,
            },
        );
        Ok(id)
    }
    #[cfg(test)]
    pub(crate) fn packet(&self, id: u64) -> Option<&[u8]> {
        self.pending.get(&id).map(|entry| entry.bytes.as_slice())
    }
    pub(crate) fn acknowledge(&mut self, ack: WriteAck) -> Result<()> {
        if ack.binding != self.spec.binding() {
            return Err("wrong mesh write lease".into());
        }
        let original = self
            .pending
            .get(&ack.id)
            .ok_or("unknown or already settled mesh write")?;
        match &ack.outcome {
            WriteOutcome::Written { bytes } if *bytes == original.bytes.len() => {}
            WriteOutcome::Failed(error) if !error.is_empty() && error.len() <= 512 => {}
            _ => return Err("invalid mesh write receipt".into()),
        }
        self.pending.remove(&ack.id);
        self.receipts.push_back(ack);
        Ok(())
    }
    pub(crate) fn stop_admission(&mut self) {
        self.stopped = true;
    }
    pub(crate) fn pending(&self) -> usize {
        self.pending.len()
    }
    pub(crate) fn take_receipts(&mut self) -> Vec<WriteAck> {
        self.receipts.drain(..).collect()
    }
    // Called only after an exact peer-writer quiescence receipt or actual host helper exit.
    pub(super) fn after_writer_closed(&mut self) {
        self.stop_admission();
        for (id, _) in std::mem::take(&mut self.pending) {
            self.receipts.push_back(WriteAck {
                binding: self.spec.binding(),
                id,
                outcome: WriteOutcome::DeliveryUnknown,
            });
        }
    }
}

/// Helper-side single writer. Its task/handle must be retained by the helper main owner.
/// If this method is cancelled after dispatch, the sticky pending ID forbids another write.
pub(crate) struct TunWriter {
    spec: MeshLeaseSpec,
    last: u64,
    pending: Option<u64>,
    stop_cutoff: Option<u64>,
}
impl TunWriter {
    pub(crate) fn new(spec: MeshLeaseSpec) -> Self {
        Self {
            spec,
            last: 0,
            pending: None,
            stop_cutoff: None,
        }
    }
    pub(crate) async fn write(
        &mut self,
        device: &tun_rs::AsyncDevice,
        binding: PeerBinding,
        id: u64,
        bytes: &[u8],
    ) -> Result<WriteAck> {
        self.write_result(binding, id, bytes, device.send(bytes))
            .await
    }
    pub(super) async fn write_result(
        &mut self,
        binding: PeerBinding,
        id: u64,
        bytes: &[u8],
        actual_write: impl std::future::Future<Output = std::io::Result<usize>>,
    ) -> Result<WriteAck> {
        self.begin(binding, id, bytes)?;
        let actual = actual_write.await;
        Ok(self.complete(id, bytes.len(), actual))
    }
    pub(super) fn stop(&mut self, cutoff: u64) -> Result<()> {
        if cutoff < self.last || self.stop_cutoff.is_some_and(|saved| saved != cutoff) {
            return Err("changed or stale peer write cutoff".into());
        }
        self.stop_cutoff = Some(cutoff);
        Ok(())
    }
    pub(super) fn quiescence(&self) -> Option<PeerQuiescence> {
        let cutoff = self.stop_cutoff?;
        if self.pending.is_some() {
            return None;
        }
        Some(PeerQuiescence {
            binding: self.spec.binding(),
            cutoff,
        })
    }
    /// Only the original successfully joined worker may close a cancelled send.
    /// This returns writer closure, never a successful packet-delivery receipt.
    pub(super) fn close_after_task_join(
        &mut self,
        cutoff: u64,
        _joined: &super::writer_task::WriterJoined,
    ) -> Result<PeerQuiescence> {
        self.stop(cutoff)?;
        self.pending = None;
        self.quiescence()
            .ok_or_else(|| "joined writer did not close".into())
    }
    fn begin(&mut self, binding: PeerBinding, id: u64, bytes: &[u8]) -> Result<()> {
        if binding != self.spec.binding()
            || self.stop_cutoff.is_some()
            || self.pending.is_some()
            || self.last.checked_add(1) != Some(id)
        {
            return Err("mesh writer binding/order or original write unresolved".into());
        }
        self.spec.packet(bytes, true)?;
        self.last = id;
        self.pending = Some(id);
        Ok(())
    }
    fn complete(&mut self, id: u64, length: usize, actual: std::io::Result<usize>) -> WriteAck {
        debug_assert_eq!(self.pending, Some(id));
        self.pending = None;
        let outcome = match actual {
            Ok(bytes) if bytes == length => WriteOutcome::Written { bytes },
            Ok(_) => WriteOutcome::Failed("original TUN write returned a short length".into()),
            Err(_) => WriteOutcome::Failed("original TUN write failed".into()),
        };
        WriteAck {
            binding: self.spec.binding(),
            id,
            outcome,
        }
    }
}

/// Produced only when the original peer writer is stopped and its in-flight send returned.
/// Future wire decoding must bind this receipt to the original authenticated helper channel.
#[derive(Clone, Debug, PartialEq, Eq)]
/// Original FIFO writer stop after returned sends, or permanent worker stop and actual join.
/// Missing ACKs remain DeliveryUnknown; this is never a successful write receipt.
pub(crate) struct PeerQuiescence {
    binding: PeerBinding,
    cutoff: u64,
}
impl PeerQuiescence {
    // Only the fixed original helper-channel decoder may translate this wire receipt.
    pub(super) fn from_original_channel(binding: PeerBinding, cutoff: u64) -> Self {
        Self { binding, cutoff }
    }
    pub(crate) fn binding(&self) -> PeerBinding {
        self.binding
    }
    pub(crate) fn cutoff(&self) -> u64 {
        self.cutoff
    }
}

#[cfg(test)]
#[path = "writes_tests.rs"]
mod tests;
