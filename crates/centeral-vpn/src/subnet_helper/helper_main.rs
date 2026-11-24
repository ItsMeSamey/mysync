//! Original fixed-role consumer helper. Provider authority and root resources stay separate.
use super::{
    channel::{Reader, Writer},
    helper_io::{IoEvent, TunWorkers, WriteResult},
    protocol::{Binding, Frame, RouterStatus},
    role::Invocation,
    spec::{Result, Role, Spec, TunDirection},
};
use crate::{
    ip_plan::OwnedLinkName,
    route_executor::allocation::subnet_consumer::{ConsumerRouteLease, Operation, Receipt},
};
use std::{
    collections::VecDeque,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::{Instant, timeout, timeout_at};

/// Not serializable or cloneable. Only this original dispatcher constructs it after
/// its retained reader/writer joins, or a proven failure before either task started.
/// The dispatcher retains it while the executor borrows it across cleanup awaits.
pub(crate) struct ConsumerIoQuiescence {
    allocation: [u8; 16],
    link: OwnedLinkName,
}
impl ConsumerIoQuiescence {
    pub(crate) fn allocation(&self) -> [u8; 16] {
        self.allocation
    }
    pub(crate) fn link(&self) -> &OwnedLinkName {
        &self.link
    }
}
const OWNER_SILENCE: Duration = Duration::from_secs(10);
const FINAL_PUBLICATION: Duration = Duration::from_secs(2);
const OUTBOX_BOUND: usize = 4;
const ROUTER_STATUS_INTERVAL: Duration = Duration::from_secs(5);

#[cfg(test)]
#[path = "helper_main_tests.rs"]
mod tests;

/// All operations, TUN tasks, partial frames and cleanup proof remain in one owner.
struct Driver {
    spec: Spec,
    binding: Binding,
    reader: Reader,
    writer: Writer,
    root: ConsumerRouteLease,
    root_pending: bool,
    workers: Option<TunWorkers>,
    quiescence: Option<ConsumerIoQuiescence>,
    prepared: bool,
    enabled: bool,
    stopping: bool,
    outgoing: VecDeque<Frame>,
    writing: bool,
    final_acks: VecDeque<WriteResult>,
    writer_closed: bool,
    resources_closed: bool,
    pending_write: Option<(u64, usize)>,
    last_write: u64,
    last_packet: u64,
    heartbeat: u64,
    heard_at: Instant,
    next_router_status: Instant,
    router_status_sequence: u64,
    pending_router_status: Option<(u64, RouterStatus)>,
    status_must_yield: bool,
}
fn now_ms() -> Result<u64> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "Current subnet clock unavailable")?
        .as_millis();
    u64::try_from(millis).map_err(|_| "Current subnet clock exceeds bound".into())
}
impl Driver {
    fn stop(&mut self) {
        self.stopping = true;
        self.enabled = false;
        self.pending_router_status = None;
        if let Some(workers) = &self.workers {
            workers.request_stop();
        }
    }
    fn queue(&mut self, frame: Frame) -> Result<()> {
        if self.outgoing.len() >= OUTBOX_BOUND {
            return Err("Original helper output bound reached".into());
        }
        self.outgoing.push_back(frame);
        Ok(())
    }
    fn stage(&mut self) -> Result<()> {
        if !self.writing && self.outgoing.is_empty() {
            if let Some(ack) = self.final_acks.front().copied() {
                self.settle(ack)?;
                self.final_acks.pop_front();
            } else if self.writer_closed {
                self.queue(Frame::WriterClosed {
                    binding: self.binding.clone(),
                })?;
                self.writer_closed = false;
            } else if self.resources_closed {
                self.queue(Frame::ResourcesClosed {
                    binding: self.binding.clone(),
                })?;
                self.resources_closed = false;
            }
        }
        // Coalesce one nonterminal observation outside the bounded packet/ACK
        // outbox. At most one status can overtake a queued ordinary frame,
        // even when a slow flush lets multiple observations replace that slot.
        if !self.writing
            && !self.stopping
            && (!self.status_must_yield || self.outgoing.is_empty())
            && let Some((sequence, status)) = self.pending_router_status
        {
            self.writer
                .begin(&Frame::RouterStatus {
                    binding: self.binding.clone(),
                    sequence,
                    status,
                })
                .map_err(|_| "Original router status publication unavailable")?;
            self.pending_router_status = None;
            self.status_must_yield = true;
            self.writing = true;
        }
        if !self.writing
            && let Some(frame) = self.outgoing.front()
        {
            self.writer
                .begin(frame)
                .map_err(|_| "Original helper output unavailable")?;
            self.outgoing.pop_front();
            self.writing = true;
            self.status_must_yield = false;
        }
        Ok(())
    }
    fn settle(&mut self, result: WriteResult) -> Result<()> {
        let (id, length) = self.pending_write.ok_or("Original helper write absent")?;
        let frame = match result {
            WriteResult::Written { id: actual, bytes }
                if actual == id && usize::from(bytes) == length =>
            {
                Frame::Written {
                    binding: self.binding.clone(),
                    id,
                    bytes,
                }
            }
            WriteResult::NotAttempted { id: actual } if actual == id => Frame::NotAttempted {
                binding: self.binding.clone(),
                id,
            },
            _ => return Err("Original helper write receipt differs".into()),
        };
        self.queue(frame)?;
        self.pending_write = None;
        Ok(())
    }
    async fn observe(&mut self, frame: Frame) -> Result<()> {
        if frame.binding() != Some(&self.binding) {
            return Err("Original helper binding differs".into());
        }
        self.spec.check_live(now_ms()?)?;
        if self.workers.as_ref().is_some_and(TunWorkers::ended) {
            return Err("Original TUN task ended before control admission".into());
        }
        match frame {
            Frame::Stop { .. } => self.stop(),
            Frame::Heartbeat { sequence, .. } if sequence > self.heartbeat => {
                self.heartbeat = sequence;
                self.heard_at = Instant::now();
            }
            Frame::Enable { .. }
                if self.prepared && !self.enabled && !self.root_pending && !self.stopping =>
            {
                self.root.start(Operation::Enable {
                    underlays: self.spec.fields().underlays.clone(),
                })?;
                self.root_pending = true;
                self.heard_at = Instant::now();
            }
            Frame::PacketToTun { id, bytes, .. }
                if self.enabled
                    && !self.stopping
                    && self.pending_write.is_none()
                    && id > self.last_write =>
            {
                self.spec.packet_for_tun(&bytes, TunDirection::WriteToTun)?;
                self.pending_write = Some((id, bytes.len()));
                self.last_write = id;
                let admitted = self
                    .workers
                    .as_ref()
                    .ok_or("Original TUN tasks absent")?
                    .enqueue(id, bytes);
                if admitted.is_err() {
                    self.settle(WriteResult::NotAttempted { id })?;
                    return Err("Original TUN queue admission failed".into());
                }
                self.heard_at = Instant::now();
            }
            _ => return Err("Original helper transition unavailable".into()),
        }
        Ok(())
    }
    async fn root_finished(&mut self, result: Result<Receipt>) -> Result<()> {
        self.root_pending = false;
        let receipt = result?;
        // A late successful original operation after Stop supplies cleanup facts only.
        if self.stopping {
            return Ok(());
        }
        if self.workers.as_ref().is_some_and(TunWorkers::ended) {
            return Err("Original TUN task ended during root operation".into());
        }
        match receipt {
            Receipt::Prepared(link) if !self.prepared => {
                self.spec.check_live(now_ms()?)?;
                let device = self.root.packet_device().await?;
                match TunWorkers::start(self.spec.clone(), link.clone(), device) {
                    Ok(workers) => self.workers = Some(workers),
                    Err(error) => {
                        // start validates before spawning either task. Its sole input Arc
                        // has been dropped on this error; executor still verifies fd identity.
                        self.quiescence = Some(ConsumerIoQuiescence {
                            allocation: self.spec.fields().allocation,
                            link,
                        });
                        return Err(error);
                    }
                }
                self.prepared = true;
                self.queue(Frame::Prepared {
                    binding: self.binding.clone(),
                    ifindex: link.index,
                    ifname: link.name,
                })?;
            }
            Receipt::Enabled if self.prepared => {
                self.spec.check_live(now_ms()?)?;
                self.enabled = true;
                self.next_router_status = Instant::now();
                self.queue(Frame::Enabled {
                    binding: self.binding.clone(),
                })?;
            }
            Receipt::RouterStatus(status)
                if self.enabled && self.spec.fields().role == Role::Router =>
            {
                self.router_status_sequence = self
                    .router_status_sequence
                    .checked_add(1)
                    .ok_or("Original router observation sequence exhausted")?;
                self.pending_router_status = Some((self.router_status_sequence, status));
            }
            _ => return Err("Original root operation receipt differs".into()),
        }
        Ok(())
    }
    async fn drive(&mut self) -> Result<()> {
        self.root.start(Operation::Prepare {
            underlays: self.spec.fields().underlays.clone(),
        })?;
        self.root_pending = true;
        while !self.stopping {
            self.spec.check_live(now_ms()?)?;
            // Independent of enabled state and packet/output capacity; the existing
            // bounded tick also detects termination when only heartbeats can progress.
            if self.workers.as_ref().is_some_and(TunWorkers::ended) {
                return Err("Original TUN task ended".into());
            }
            if Instant::now().duration_since(self.heard_at) >= OWNER_SILENCE {
                return Err("Original Provider heartbeat expired".into());
            }
            if self.enabled
                && self.spec.fields().role == Role::Router
                && !self.root_pending
                && Instant::now() >= self.next_router_status
            {
                self.root.start(Operation::InspectRouter)?;
                self.root_pending = true;
                self.next_router_status = Instant::now() + ROUTER_STATUS_INTERVAL;
            }
            self.stage()?;
            let tick = Instant::now() + Duration::from_millis(250);
            tokio::select! {
                received = self.reader.receive() => match received {
                    Ok(Some(frame)) => self.observe(frame).await?,
                    Ok(None) => self.stop(),
                    Err(_) => return Err("Original Provider channel failed".into()),
                },
                result = self.root.wait(), if self.root_pending => {
                    self.root_finished(result).await?;
                },
                flushed = self.writer.flush(), if self.writing => {
                    flushed.map_err(|_| "Original helper publication failed")?;
                    self.writing = false;
                },
                event = async { self.workers.as_mut().expect("guarded original workers").progress().await },
                    if self.workers.is_some() && self.enabled && self.outgoing.len() < 2 => {
                    match event {
                        IoEvent::Ack(ack) => self.settle(ack)?,
                        IoEvent::Packet(bytes) => {
                            self.spec.packet_for_tun(&bytes, TunDirection::ReadFromTun)?;
                            self.last_packet = self.last_packet.checked_add(1)
                                .filter(|id| *id <= i64::MAX as u64).ok_or("Original packet sequence exhausted")?;
                            self.queue(Frame::PacketFromTun { binding: self.binding.clone(), id: self.last_packet, bytes })?;
                        }
                        IoEvent::Ended => return Err("Original TUN task ended".into()),
                    }
                },
                _ = tokio::time::sleep_until(tick) => {}
            }
        }
        Ok(())
    }
    /// Cleanup is independent of Provider output capacity. No root operation is detached.
    async fn cleanup(&mut self) -> Result<()> {
        self.stop();
        let mut errors = Vec::new();
        if self.root_pending {
            let _retained_outcome = self.root.wait().await;
            self.root_pending = false;
        }
        if let Some(workers) = &mut self.workers {
            let joined = workers.join().await?;
            let proof = ConsumerIoQuiescence {
                allocation: joined.allocation(),
                link: joined.link().clone(),
            };
            let final_ack = joined.take_final_ack();
            let not_attempted = joined.take_not_attempted();
            // Unknown sends stay unsettled; actual writer closure converts their
            // original Provider ledger entry to unknown, never to NotAttempted.
            if joined
                .unknown()
                .is_some_and(|id| self.pending_write.map(|pending| pending.0) != Some(id))
            {
                errors.push("Original interrupted write identity differs".to_owned());
            }
            if joined.failed() {
                errors.push("Original TUN I/O failed".to_owned());
            }
            self.quiescence = Some(proof);
            while let Ok(ack) = workers.acks.try_recv() {
                self.final_acks.push_back(ack);
            }
            if let Some(ack) = final_ack {
                self.final_acks.push_back(ack);
            }
            if let Some(id) = not_attempted {
                self.final_acks.push_back(WriteResult::NotAttempted { id });
            }
        }
        if let Some(proof) = &self.quiescence {
            self.root.record_quiescence(proof).await?;
        }
        self.root.start(Operation::Close)?;
        self.root_pending = true;
        let result = self.root.wait().await;
        self.root_pending = false;
        if !matches!(result?, Receipt::Closed) {
            return Err("Original root closure unavailable".into());
        }
        // Terminal receipts have dedicated retained slots, not competition with
        // buffered packets or final ACKs for the ordinary bounded data outbox.
        self.writer_closed = true;
        self.resources_closed = true;
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
    async fn publish_final(&mut self) -> Result<()> {
        let deadline = Instant::now() + FINAL_PUBLICATION;
        while self.writing
            || !self.outgoing.is_empty()
            || !self.final_acks.is_empty()
            || self.writer_closed
            || self.resources_closed
        {
            self.stage()?;
            timeout_at(deadline, self.writer.flush())
                .await
                .map_err(|_| "Original final publication deadline")?
                .map_err(|_| "Original final publication failed")?;
            self.writing = false;
        }
        timeout_at(deadline, self.writer.close_channel())
            .await
            .map_err(|_| "Original helper channel close deadline")?
            .map_err(|_| "Original helper channel close failed".into())
    }
}

pub(crate) async fn run() -> Result<bool> {
    let mut invocation =
        Invocation::take_inherited().map_err(|_| "Original subnet invocation unavailable")?;
    timeout(Duration::from_secs(10), invocation.bootstrap())
        .await
        .map_err(|_| "Original subnet bootstrap deadline")??;
    let (user, provider_pid, spec, reader, writer) = invocation.into_owned_parts()?;
    let root = ConsumerRouteLease::reserve(spec.clone(), user, provider_pid)?;
    let mut driver = Driver {
        binding: Binding::of(&spec),
        spec,
        reader,
        writer,
        root,
        root_pending: false,
        workers: None,
        quiescence: None,
        prepared: false,
        enabled: false,
        stopping: false,
        outgoing: VecDeque::new(),
        writing: false,
        pending_write: None,
        final_acks: VecDeque::new(),
        writer_closed: false,
        resources_closed: false,
        last_write: 0,
        last_packet: 0,
        heartbeat: 0,
        heard_at: Instant::now(),
        next_router_status: Instant::now(),
        router_status_sequence: 0,
        pending_router_status: None,
        status_must_yield: false,
    };
    let operation = driver.drive().await;
    let cleanup = driver.cleanup().await;
    let publication = driver.publish_final().await;
    // Child exit alone never promotes failed/missing cleanup or lost receipts.
    Ok(operation.is_ok() && cleanup.is_ok() && publication.is_ok())
}
