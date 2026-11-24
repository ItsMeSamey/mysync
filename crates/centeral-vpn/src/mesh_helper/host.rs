//! One host owner and bounded per-peer packet ledgers. No native route activation here.
use super::spec::{HostBinding, MAX_PENDING, MeshLeaseSpec, PeerBinding, Result};
use super::writes::{PeerQuiescence, WriteAck, Writes};
use crate::helper_launcher::{ChildCompletion, HelperChild};
use std::collections::{BTreeMap, VecDeque};
use tokio::time::Instant;

// An implementation memory bound, not a claim of collision-free address capacity.
const MAX_PEERS: usize = 32;
struct Peer<G> {
    writes: Writes<G>,
    stopped: bool,
    quiesced: bool,
}
pub(crate) struct HostLedger<G> {
    binding: HostBinding,
    last_sequence: u64,
    stopped: bool,
    peers: BTreeMap<u64, Peer<G>>,
    retired_receipts: VecDeque<WriteAck>,
}
impl<G> HostLedger<G> {
    pub(crate) fn new(binding: HostBinding) -> Self {
        Self {
            binding,
            last_sequence: 0,
            stopped: false,
            peers: BTreeMap::new(),
            retired_receipts: VecDeque::new(),
        }
    }
    #[cfg(test)]
    pub(crate) fn binding(&self) -> &HostBinding {
        &self.binding
    }
    /// The existing Provider must validate live authority and exact native route ownership.
    /// This only enrolls an immutable peer packet ledger; it cannot make native Ready.
    pub(crate) fn register_peer(&mut self, spec: MeshLeaseSpec) -> Result<bool> {
        if self.stopped || !self.binding.accepts(&spec) {
            return Err("wrong or stopped mesh host".into());
        }
        let sequence = spec.binding().sequence;
        if let Some(peer) = self.peers.get(&sequence) {
            return if !peer.stopped && peer.writes.spec() == &spec {
                Ok(false)
            } else {
                Err("mesh grant changed or already stopping".into())
            };
        }
        if self.last_sequence.checked_add(1) != Some(sequence) || self.peers.len() >= MAX_PEERS {
            return Err("stale/exhausted mesh grant sequence or peer bound".into());
        }
        if self.peers.values().any(|peer| {
            let saved = peer.writes.spec().fields();
            saved.peer_device == spec.fields().peer_device || saved.peer == spec.fields().peer
        }) {
            return Err("peer identity/address already owned by this host".into());
        }
        self.last_sequence = sequence;
        self.peers.insert(
            sequence,
            Peer {
                writes: Writes::new(spec),
                stopped: false,
                quiesced: false,
            },
        );
        Ok(true)
    }
    fn peer_mut(&mut self, binding: PeerBinding) -> Result<&mut Peer<G>> {
        let peer = self
            .peers
            .get_mut(&binding.sequence)
            .ok_or("unknown mesh peer grant")?;
        if peer.writes.spec().binding() != binding {
            return Err("wrong mesh peer binding".into());
        }
        Ok(peer)
    }
    fn occupied(&self) -> usize {
        self.retired_receipts.len()
            + self
                .peers
                .values()
                .map(|peer| peer.writes.occupied())
                .sum::<usize>()
    }
    pub(crate) fn has_capacity(&self) -> bool {
        !self.stopped && self.occupied() < MAX_PENDING
    }
    pub(crate) fn admit(
        &mut self,
        binding: PeerBinding,
        bytes: Vec<u8>,
        owner: G,
    ) -> std::result::Result<u64, (String, G)> {
        if self.stopped || self.occupied() >= MAX_PENDING {
            return Err(("mesh host stopped or aggregate queue full".into(), owner));
        }
        let peer = match self.peer_mut(binding) {
            Ok(peer) => peer,
            Err(error) => return Err((error, owner)),
        };
        if peer.stopped {
            return Err(("mesh peer stopped".into(), owner));
        }
        peer.writes.admit(bytes, owner)
    }
    pub(crate) fn acknowledge(&mut self, ack: WriteAck) -> Result<()> {
        self.peer_mut(ack.binding)?.writes.acknowledge(ack)
    }
    /// Returns the original write cutoff for the authenticated helper StopPeer request.
    pub(crate) fn stop_peer(&mut self, binding: PeerBinding) -> Result<u64> {
        let peer = self.peer_mut(binding)?;
        peer.stopped = true;
        peer.writes.stop_admission();
        Ok(peer.writes.cutoff())
    }
    /// Not called merely because a Provider queue is empty or a timeout elapsed.
    pub(crate) fn peer_writer_quiesced(&mut self, receipt: PeerQuiescence) -> Result<()> {
        let peer = self.peer_mut(receipt.binding())?;
        if !peer.stopped || receipt.cutoff() != peer.writes.cutoff() {
            return Err("mesh peer write cutoff not stopped/exact".into());
        }
        peer.writes.after_writer_closed();
        peer.quiesced = true;
        Ok(())
    }
    /// Ledger-only removal AFTER the native owner separately proves exact peer-route cleanup.
    /// The original monotonic sequence remains fenced; no unbounded tombstone list is needed.
    pub(crate) fn forget_quiesced_peer(&mut self, binding: PeerBinding) -> Result<()> {
        let peer = self.peer_mut(binding)?;
        if !peer.stopped || !peer.quiesced || peer.writes.pending() != 0 {
            return Err("mesh peer writer closure remains pending".into());
        }
        let mut peer = self
            .peers
            .remove(&binding.sequence)
            .ok_or("original mesh peer missing")?;
        self.retired_receipts.extend(peer.writes.take_receipts());
        Ok(())
    }
    pub(crate) fn stop_host_admission(&mut self) {
        self.stopped = true;
        for peer in self.peers.values_mut() {
            peer.stopped = true;
            peer.writes.stop_admission();
        }
    }
    pub(crate) fn take_receipts(&mut self) -> Vec<WriteAck> {
        let mut result: Vec<_> = self.retired_receipts.drain(..).collect();
        for peer in self.peers.values_mut() {
            result.extend(peer.writes.take_receipts());
        }
        result
    }
    pub(crate) fn pending(&self) -> usize {
        self.peers.values().map(|peer| peer.writes.pending()).sum()
    }
    fn after_helper_exit(&mut self) {
        self.stop_host_admission();
        for peer in self.peers.values_mut() {
            peer.writes.after_writer_closed();
            peer.quiesced = true;
        }
    }
}

/// Registered in the Provider's retained retirement owner BEFORE transport handoff/admission.
/// One actual helper belongs to the host, never to an individual peer grant.
pub(crate) struct RetainedHostWrites<G> {
    child: HelperChild,
    ledger: HostLedger<G>,
    joined: Option<String>,
}
impl<G> RetainedHostWrites<G> {
    pub(crate) fn new(child: HelperChild, binding: HostBinding) -> Self {
        Self {
            child,
            ledger: HostLedger::new(binding),
            joined: None,
        }
    }
    pub(crate) fn ledger(&mut self) -> &mut HostLedger<G> {
        &mut self.ledger
    }
    pub(crate) fn take_transport(&mut self) -> Result<std::os::unix::net::UnixStream> {
        self.child.take_transport().map_err(|e| e.to_string())
    }
    /// Ordinary host stop/EOF precedes this wait. Cancel/timeout retains every peer's work.
    /// Actual Exited permits unknown-delivery retirement, not successful route cleanup.
    pub(crate) async fn wait_original_helper(&mut self, deadline: Instant) -> Result<bool> {
        if self.joined.is_some() {
            return Ok(true);
        }
        match self
            .child
            .wait_until_exit(deadline)
            .await
            .map_err(|e| e.to_string())?
        {
            ChildCompletion::Pending { .. } => Ok(false),
            ChildCompletion::Exited(status) => {
                self.joined = Some(status.to_string());
                self.ledger.after_helper_exit();
                Ok(true)
            }
        }
    }
    pub(crate) fn joined_status(&self) -> Option<&str> {
        self.joined.as_deref()
    }
    pub(crate) async fn cancel_unstarted(&mut self, deadline: Instant) -> Result<bool> {
        if self.joined.is_some() {
            return Ok(true);
        }
        match self
            .child
            .cancel_before_protocol(deadline)
            .await
            .map_err(|e| e.to_string())?
        {
            ChildCompletion::Pending { .. } => Ok(false),
            ChildCompletion::Exited(status) => {
                self.joined = Some(status.to_string());
                self.ledger.after_helper_exit();
                Ok(true)
            }
        }
    }
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod tests;
