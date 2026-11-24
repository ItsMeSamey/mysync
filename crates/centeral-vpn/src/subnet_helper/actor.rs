//! Retained Provider-side protocol state only. It owns no OS resource or service capability.
//! The surrounding owner must retain the original child, native Cleanup and actual tasks.
use super::protocol::{Binding, Failure, Frame, RouterStatus, Side};
use super::spec::{Result, Role, Spec};
use crate::ip_plan::OwnedLinkName;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settlement {
    Written,
    NotAttempted,
}
#[derive(Clone, PartialEq, Eq)]
pub enum Event {
    None,
    PreparedNeedsVerification(OwnedLinkName),
    EnabledClaim,
    Packet { id: u64, bytes: Vec<u8> },
    Settled { id: u64, outcome: Settlement },
    WriterClosedClaim,
    ResourcesClosedClaim,
    Failed(Failure),
    RouterStatus(RouterStatus),
}
#[derive(Clone, Debug)]
struct Pending {
    id: u64,
    bytes: Vec<u8>,
    flushed: bool,
    settlement: Option<Settlement>,
}
/// No constructor launches a child, configures a route or manufactures current authority.
pub struct ProviderActor {
    spec: Spec,
    binding: Binding,
    provider_pid: u32,
    outbox: Option<Frame>,
    started: bool,
    open_possible: bool,
    open_flushed: bool,
    prepared: bool,
    enable_flushed: bool,
    enabled: bool,
    stopping: bool,
    stop_sent: bool,
    writer_closed: bool,
    resources_closed: bool,
    child_exited: bool,
    pending: Option<Pending>,
    router_status_sequence: u64,
    heartbeat: u64,
    last_admitted: u64,
    last_received: u64,
    last_settled: Option<(u64, Settlement, usize)>,
}
impl ProviderActor {
    pub fn new(spec: Spec, original_provider_pid: u32) -> Result<Self> {
        if original_provider_pid == 0 {
            return Err("Original Provider PID absent".into());
        }
        let binding = Binding::of(&spec);
        Ok(Self {
            spec,
            binding,
            provider_pid: original_provider_pid,
            outbox: None,
            started: false,
            open_possible: false,
            open_flushed: false,
            prepared: false,
            enable_flushed: false,
            enabled: false,
            stopping: false,
            stop_sent: false,
            writer_closed: false,
            resources_closed: false,
            child_exited: false,
            pending: None,
            router_status_sequence: 0,
            heartbeat: 0,
            last_admitted: 0,
            last_received: 0,
            last_settled: None,
        })
    }
    pub fn outgoing(&self) -> Option<&Frame> {
        self.outbox.as_ref()
    }
    /// Queued only after the surrounding owner revalidates the original Provider.
    /// A busy partial frame is never replaced to make room for a heartbeat.
    pub fn heartbeat(&mut self, now_ms: u64) -> Result<bool> {
        self.spec.check_live(now_ms)?;
        if self.stopping || !self.open_flushed || self.outbox.is_some() {
            return Ok(false);
        }
        self.heartbeat = self
            .heartbeat
            .checked_add(1)
            .ok_or("Subnet heartbeat sequence exhausted")?;
        self.outbox = Some(Frame::Heartbeat {
            binding: self.binding.clone(),
            sequence: self.heartbeat,
        });
        Ok(true)
    }
    pub fn can_queue_write(&self) -> bool {
        self.enabled && !self.stopping && self.outbox.is_none() && self.pending.is_none()
    }
    pub fn can_queue_enable(&self) -> bool {
        self.prepared && !self.stopping && !self.enable_flushed && self.outbox.is_none()
    }
    /// Called only after the retained channel reports the entire original frame flushed.
    /// This is not helper acceptance or native success.
    pub fn local_frame_flushed(&mut self) -> Result<()> {
        let frame = self.outbox.take().ok_or("Original frame absent")?;
        match frame {
            Frame::Open { .. } => self.open_flushed = true,
            Frame::Enable { .. } => self.enable_flushed = true,
            Frame::PacketToTun { id, .. } => {
                let pending = self.pending.as_mut().ok_or("Original write absent")?;
                if pending.id != id {
                    return Err("Original write identity changed".into());
                }
                pending.flushed = true;
            }
            Frame::Stop { .. } => self.stop_sent = true,
            _ => {}
        }
        self.queue_stop_if_possible();
        Ok(())
    }
    pub fn request_stop(&mut self) {
        self.stopping = true;
        self.enabled = false;
        self.queue_stop_if_possible();
    }
    fn queue_stop_if_possible(&mut self) {
        if self.stopping
            && self.open_possible
            && !self.stop_sent
            && self.outbox.is_none()
            && !self.child_exited
            && !self.resources_closed
        {
            self.outbox = Some(Frame::Stop {
                binding: self.binding.clone(),
            });
        }
    }
    /// Only after actual helper plan readback and fresh original Provider authority.
    /// This queues a command; it does not fulfill the planner's requirements itself.
    pub fn enable_after_verification(&mut self, now_ms: u64) -> Result<()> {
        self.spec.check_live(now_ms)?;
        if self.stopping || !self.prepared || self.enable_flushed || self.outbox.is_some() {
            return Err("Original prepared subnet helper not available for Enable".into());
        }
        self.outbox = Some(Frame::Enable {
            binding: self.binding.clone(),
        });
        Ok(())
    }
    /// The actual counted Packet remains in the surrounding native lease's ledger.
    /// Exact repeated poll observation never publishes another write frame.
    pub fn queue_write(&mut self, id: u64, bytes: Vec<u8>, now_ms: u64) -> Result<bool> {
        self.spec.check_live(now_ms)?;
        if self.stopping || !self.enabled {
            return Err("Original subnet helper admission closed".into());
        }
        if let Some(pending) = &self.pending {
            return if pending.id == id && pending.bytes == bytes {
                Ok(false)
            } else {
                Err("Original native write still pending".into())
            };
        }
        if self.outbox.is_some() || id == 0 || id > i64::MAX as u64 || id <= self.last_admitted {
            return Err("Original native write ID/frame unavailable".into());
        }
        self.spec
            .packet(&bytes, self.spec.fields().role == Role::Router)?;
        self.outbox = Some(Frame::PacketToTun {
            binding: self.binding.clone(),
            id,
            bytes: bytes.clone(),
        });
        self.pending = Some(Pending {
            id,
            bytes,
            flushed: false,
            settlement: None,
        });
        self.last_admitted = id;
        Ok(true)
    }
    pub fn observe(&mut self, frame: Frame) -> Result<Event> {
        let result = self.observe_inner(frame);
        if result.is_err() {
            self.request_stop();
        }
        result
    }
    fn observe_inner(&mut self, frame: Frame) -> Result<Event> {
        frame
            .validate()
            .map_err(|_| "Invalid subnet helper receipt")?;
        if frame.side() != Side::Helper || frame.binding().is_some_and(|b| b != &self.binding) {
            return Err("Receipt does not belong to original subnet helper".into());
        }
        match frame {
            Frame::Started { provider_pid } => {
                if self.started || provider_pid != self.provider_pid {
                    return Err("Original helper PID/start differs".into());
                }
                self.started = true;
                if !self.stopping {
                    self.outbox = Some(Frame::Open {
                        provider_pid,
                        fields: self.spec.fields().clone(),
                    });
                    self.open_possible = true;
                }
                Ok(Event::None)
            }
            Frame::Prepared {
                ifindex, ifname, ..
            } => {
                if !self.open_flushed
                    || self.prepared
                    || self.writer_closed
                    || self.resources_closed
                {
                    return Err("Unexpected original native preparation receipt".into());
                }
                self.prepared = true;
                Ok(Event::PreparedNeedsVerification(OwnedLinkName {
                    index: ifindex,
                    name: ifname,
                }))
            }
            Frame::Enabled { .. } => {
                if !self.enable_flushed
                    || self.enabled
                    || self.writer_closed
                    || self.resources_closed
                {
                    return Err("Unexpected original native Enable receipt".into());
                }
                if self.stopping {
                    return Ok(Event::None);
                }
                self.enabled = true;
                Ok(Event::EnabledClaim)
            }
            Frame::PacketFromTun { id, bytes, .. } => {
                if id <= self.last_received {
                    return Err("Native packet identity repeated".into());
                }
                self.spec
                    .packet(&bytes, self.spec.fields().role == Role::Consumer)?;
                // Original buffered data may precede terminal receipts after Stop/exit.
                // Validate it, but do not reopen admission or report delivery.
                if self.stopping {
                    return Ok(Event::None);
                }
                if !self.enabled {
                    return Err("Native packet admission closed".into());
                }
                self.last_received = id;
                Ok(Event::Packet { id, bytes })
            }
            Frame::Written { id, bytes, .. } => {
                self.settle(id, Settlement::Written, Some(usize::from(bytes)))
            }
            Frame::NotAttempted { id, .. } => self.settle(id, Settlement::NotAttempted, None),
            Frame::WriterClosed { .. } => {
                if !self.open_possible {
                    return Err("Writer closure before original Open".into());
                }
                self.request_stop();
                if self.writer_closed {
                    return Ok(Event::None);
                }
                self.writer_closed = true;
                // Pending ID is retained: caller must map actual writer/descriptor closure to
                // its exact Cleanup, not silently convert the write to success/NotAttempted.
                Ok(Event::WriterClosedClaim)
            }
            Frame::ResourcesClosed { .. } => {
                if !self.open_possible || !self.writer_closed {
                    return Err("Resource closure lacks original writer closure".into());
                }
                self.resources_closed = true;
                self.request_stop();
                Ok(Event::ResourcesClosedClaim)
            }
            Frame::RouterStatus {
                sequence, status, ..
            } => {
                if self.spec.fields().role != Role::Router || !status.valid() || sequence == 0 {
                    return Err("Invalid original router status".into());
                }
                if self.stopping {
                    return Ok(Event::None);
                }
                if !self.enabled {
                    return Err("Router status before enable receipt".into());
                }
                if sequence <= self.router_status_sequence {
                    return Ok(Event::None);
                }
                self.router_status_sequence = sequence;
                Ok(Event::RouterStatus(status))
            }
            Frame::Failed { code, .. } => {
                self.request_stop();
                Ok(Event::Failed(code))
            }
            _ => Err("Unexpected original subnet helper frame".into()),
        }
    }
    fn settle(&mut self, id: u64, outcome: Settlement, bytes: Option<usize>) -> Result<Event> {
        if let Some((previous_id, previous_outcome, length)) = self.last_settled
            && previous_id == id
        {
            return if previous_outcome == outcome && bytes.is_none_or(|n| n == length) {
                Ok(Event::None)
            } else {
                Err("Original settled receipt differs".into())
            };
        }
        let pending = self.pending.as_mut().ok_or("Original write not pending")?;
        if let Some(recorded) = pending.settlement {
            return if pending.id == id
                && recorded == outcome
                && bytes.is_none_or(|n| n == pending.bytes.len())
            {
                Ok(Event::Settled { id, outcome })
            } else {
                Err("Original retained settlement differs".into())
            };
        }
        if self.writer_closed {
            return Err("Original write already closed with unknown outcome".into());
        }
        if pending.id != id || !pending.flushed || bytes.is_some_and(|n| n != pending.bytes.len()) {
            return Err("Original write receipt differs".into());
        }
        pending.settlement = Some(outcome);
        Ok(Event::Settled { id, outcome })
    }
    /// A successful helper ACK remains observable until applied to the exact native ledger.
    pub fn pending_settlement(&self) -> Option<(u64, Settlement)> {
        self.pending
            .as_ref()
            .and_then(|p| p.settlement.map(|outcome| (p.id, outcome)))
    }
    /// Call after the original native lease confirms idempotent settlement.
    pub fn settlement_applied(&mut self, id: u64, outcome: Settlement) -> Result<()> {
        if self
            .last_settled
            .is_some_and(|(previous_id, previous_outcome, _)| {
                previous_id == id && previous_outcome == outcome
            })
        {
            return Ok(());
        }
        if self.pending_settlement() != Some((id, outcome)) {
            return Err("Original native settlement has not been retained".into());
        }
        let pending = self.pending.take().ok_or("Original settled write absent")?;
        self.last_settled = Some((id, outcome, pending.bytes.len()));
        Ok(())
    }
    /// Actual wait of the retained original child, never EOF or an elapsed deadline.
    /// Close admission but drain bounded receipts on its retained original reader: the
    /// child wait may complete before its last Written/closure frames are consumed.
    pub fn original_child_exited(&mut self) {
        self.child_exited = true;
        self.request_stop();
    }
    pub fn pending_write(&self) -> Option<u64> {
        self.pending.as_ref().map(|p| p.id)
    }
    pub fn stopping(&self) -> bool {
        self.stopping
    }
    /// Protocol observations only; surrounding owner still settles its native Cleanup/ledger.
    pub fn helper_closure_observed(&self) -> bool {
        self.child_exited && (!self.open_possible || (self.writer_closed && self.resources_closed))
    }
}

#[cfg(test)]
#[path = "actor_tests.rs"]
mod tests;

impl std::fmt::Debug for Event {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::None => "None",
            Self::PreparedNeedsVerification(_) => "PreparedNeedsVerification",
            Self::EnabledClaim => "EnabledClaim",
            Self::Packet { .. } => "Packet",
            Self::Settled { .. } => "Settled",
            Self::WriterClosedClaim => "WriterClosedClaim",
            Self::ResourcesClosedClaim => "ResourcesClosedClaim",
            Self::Failed(_) => "Failed",
            Self::RouterStatus(_) => "RouterStatus",
        })
    }
}
