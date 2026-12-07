//! Retained original channel driver. No launcher, task spawn, route or authority grant.
use super::{
    actor::{Event, ProviderActor, Settlement},
    channel::{Reader, Writer, split_original},
    protocol::Side,
    spec::{Result, Spec},
};

/// Every event describes local protocol progress, not native readiness or delivery.
pub enum Progress {
    LocalFrameFlushed,
    Received(Event),
    ReadClosed,
}
impl std::fmt::Debug for Progress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LocalFrameFlushed => f.write_str("LocalFrameFlushed"),
            Self::Received(event) => f.debug_tuple("Received").field(event).finish(),
            Self::ReadClosed => f.write_str("ReadClosed"),
        }
    }
}

/// Store alongside the original child and native Cleanup before awaiting progress.
/// No Drop implementation reports helper, writer, packet or resource closure.
#[must_use = "retain original channel and native cleanup through actual original child closure"]
pub struct ChannelOwner {
    actor: ProviderActor,
    reader: Reader,
    writer: Writer,
    outgoing_queued: bool,
    read_closed: bool,
    write_failed: bool,
    write_closed: bool,
    child_exited: bool,
}
impl ChannelOwner {
    /// The fixed-role owner must already have verified and retained this original socket.
    /// This constructor does not authenticate an arbitrary caller-supplied channel.
    pub fn from_verified_original(
        spec: Spec,
        provider_pid: u32,
        stream: tokio::net::UnixStream,
    ) -> Result<Self> {
        let actor = ProviderActor::new(spec, provider_pid)?;
        let (reader, writer) = split_original(stream, Side::Provider);
        Ok(Self {
            actor,
            reader,
            writer,
            outgoing_queued: false,
            read_closed: false,
            write_failed: false,
            write_closed: false,
            child_exited: false,
        })
    }
    pub fn request_stop(&mut self) {
        self.actor.request_stop();
    }
    pub fn original_child_exited(&mut self) {
        self.child_exited = true;
        self.actor.original_child_exited();
    }
    pub fn stopping(&self) -> bool {
        self.actor.stopping()
    }
    pub fn heartbeat(&mut self, now_ms: u64) -> Result<bool> {
        self.actor.heartbeat(now_ms)
    }
    pub fn can_queue_write(&self) -> bool {
        !self.write_failed
            && !self.write_closed
            && !self.read_closed
            && self.actor.can_queue_write()
    }
    pub fn can_queue_enable(&self) -> bool {
        !self.write_failed
            && !self.write_closed
            && !self.read_closed
            && self.actor.can_queue_enable()
    }
    pub fn pending_write(&self) -> Option<u64> {
        self.actor.pending_write()
    }
    pub fn pending_settlement(&self) -> Option<(u64, Settlement)> {
        self.actor.pending_settlement()
    }
    pub fn settlement_applied(&mut self, id: u64, outcome: Settlement) -> Result<()> {
        self.actor.settlement_applied(id, outcome)
    }
    pub fn helper_closure_observed(&self) -> bool {
        self.actor.helper_closure_observed()
    }
    /// Actual plan readback and current Provider authority remain the surrounding owner's work.
    pub fn enable_after_verification(&mut self, now_ms: u64) -> Result<()> {
        self.actor.enable_after_verification(now_ms)
    }
    pub fn queue_write(&mut self, id: u64, bytes: Vec<u8>, now_ms: u64) -> Result<bool> {
        if self.write_failed || self.write_closed || self.read_closed {
            return Err("Original subnet channel no longer admits writes".into());
        }
        self.actor.queue_write(id, bytes, now_ms)
    }
    fn stage_original_frame(&mut self) -> Result<()> {
        if self.outgoing_queued || self.write_failed || self.write_closed || self.child_exited {
            return Ok(());
        }
        if let Some(frame) = self.actor.outgoing() {
            if self.writer.begin(frame).is_err() {
                self.write_failed = true;
                self.actor.request_stop();
                return Err("Original subnet frame publication failed".into());
            }
            // Stored before the first await. Cancelled progress resumes this same Writer.
            self.outgoing_queued = true;
        }
        Ok(())
    }
    /// Original reader/writer offsets survive cancellation. No task is detached here.
    /// Caller must retain returned packet/event before awaiting its application.
    pub async fn progress(&mut self) -> Result<Progress> {
        self.stage_original_frame()?;
        let can_write =
            self.outgoing_queued && !self.write_failed && !self.write_closed && !self.child_exited;
        if self.read_closed && !can_write {
            return Ok(Progress::ReadClosed);
        }
        let received = tokio::select! {
            received = self.reader.receive(), if !self.read_closed => received,
            flushed = self.writer.flush(), if can_write => {
                // Complete the local flush transition synchronously before another await.
                // Keeping this branch inline avoids a large control-only enum or packet boxing.
                match flushed {
                    Ok(()) => {
                        self.outgoing_queued = false;
                        if let Err(error) = self.actor.local_frame_flushed() {
                            self.actor.request_stop();
                            return Err(error);
                        }
                        return Ok(Progress::LocalFrameFlushed);
                    }
                    Err(_) => {
                        self.write_failed = true;
                        self.actor.request_stop();
                        return Err("Original subnet channel write failed; delivery unresolved".into());
                    }
                }
            },
        };
        match received {
            Ok(Some(frame)) => self.actor.observe(frame).map(Progress::Received),
            Ok(None) => {
                self.read_closed = true;
                self.actor.request_stop();
                Ok(Progress::ReadClosed)
            }
            Err(_) => {
                self.read_closed = true;
                self.actor.request_stop();
                Err("Original subnet channel read failed; cleanup unresolved".into())
            }
        }
    }
    /// Explicit outgoing-half shutdown only. This never substitutes for child/resource audit.
    /// Pending bytes and write identity remain retained even if this borrowed future is cancelled.
    pub async fn close_outgoing(&mut self) -> Result<()> {
        self.actor.request_stop();
        self.write_closed = true;
        self.writer
            .close_channel()
            .await
            .map_err(|_| "Original subnet channel shutdown unresolved".into())
    }
}

#[cfg(test)]
#[path = "frontend_tests.rs"]
mod tests;
