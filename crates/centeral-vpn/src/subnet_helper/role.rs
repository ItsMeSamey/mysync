//! Fixed subnet-role ownership and original inherited-channel bootstrap only.
//! No helper dispatch or root route executor is enabled by this module.
use super::{
    channel::{Reader, Writer, split_original},
    frontend::ChannelOwner,
    protocol::{Frame, Side},
    spec::{Result, Role, Spec},
};
use crate::{
    helper_launcher::{ChildCompletion, HelperChild},
    protocol::InvokingUser,
};
use std::io;
use tokio::time::Instant;

pub const CONSUMER_ARGUMENT: &str = "--device-subnet-consumer-stdio-v1";
pub const ROUTER_ARGUMENT: &str = "--device-subnet-router-stdio-v1";
pub(crate) fn argument(role: Role) -> &'static str {
    match role {
        Role::Consumer => CONSUMER_ARGUMENT,
        Role::Router => ROUTER_ARGUMENT,
    }
}
pub(crate) fn parse_argument(value: &str) -> io::Result<Role> {
    match value {
        CONSUMER_ARGUMENT => Ok(Role::Consumer),
        ROUTER_ARGUMENT => Ok(Role::Router),
        _ => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Invalid original subnet role",
        )),
    }
}

/// Publish this owner beside the original native Cleanup before any handoff/await.
/// Dropping it does not claim helper exit, packet settlement or resource cleanup.
#[must_use = "retain original subnet child and channel until actual closure or explicit unresolved debt"]
pub struct OriginalChild {
    child: HelperChild,
    spec: Spec,
    channel: Option<ChannelOwner>,
    transport_taken: bool,
    stopping: bool,
    exited: bool,
    channel_read_closed: bool,
    outgoing_close_attempted: bool,
}
pub enum OwnerProgress {
    Channel(super::frontend::Progress),
    Child(ChildCompletion),
    DrainPending,
    OutgoingCloseUnresolved,
    /// Original child and channel I/O ended; this is not kernel-resource cleanup.
    OriginalIoRetired,
}
impl OriginalChild {
    /// Only after an explicit selected-role request and current Provider authority checks.
    /// Current public subnet status remains Unsupported until a root executor is qualified.
    /// Returns the successfully launched child synchronously; no await can lose ownership.
    pub fn launch_with_ordinary_consent(spec: Spec) -> io::Result<Self> {
        let child =
            crate::helper_launcher::launch_subnet_with_ordinary_consent(spec.fields().role)?;
        Ok(Self {
            child,
            spec,
            channel: None,
            transport_taken: false,
            stopping: false,
            exited: false,
            channel_read_closed: false,
            outgoing_close_attempted: false,
        })
    }
    /// Once-only conversion. Any failure retains the same child for ordinary closure.
    pub fn open_original_channel(&mut self) -> Result<()> {
        if self.stopping || self.exited || self.transport_taken {
            return Err("Original subnet handoff unavailable".into());
        }
        self.transport_taken = true;
        let stream = self
            .child
            .take_transport()
            .map_err(|_| "Original subnet transport unavailable")?;
        stream
            .set_nonblocking(true)
            .map_err(|_| "Original subnet transport conversion failed")?;
        let stream = tokio::net::UnixStream::from_std(stream)
            .map_err(|_| "Original subnet transport conversion failed")?;
        self.channel = Some(ChannelOwner::from_verified_original(
            self.spec.clone(),
            std::process::id(),
            stream,
        )?);
        Ok(())
    }
    pub fn channel_mut(&mut self) -> Result<&mut ChannelOwner> {
        self.channel
            .as_mut()
            .ok_or_else(|| "Original subnet channel unavailable".into())
    }
    pub fn request_stop(&mut self) {
        self.stopping = true;
        if let Some(channel) = &mut self.channel {
            channel.request_stop();
        }
    }
    /// Only before the socket could carry a command; uses existing exact-child consent cleanup.
    pub async fn cancel_before_handoff(
        &mut self,
        deadline: Instant,
    ) -> io::Result<ChildCompletion> {
        self.request_stop();
        if self.transport_taken {
            return Err(io::Error::other(
                "Original subnet handoff requires ordinary EOF/wait",
            ));
        }
        let result = self.child.cancel_before_protocol(deadline).await?;
        self.record_completion(&result);
        Ok(result)
    }
    /// EOF, a protocol receipt, or a deadline never substitutes for this actual original wait.
    pub async fn wait_original(&mut self, deadline: Instant) -> io::Result<ChildCompletion> {
        let result = self.child.wait_until_exit(deadline).await?;
        self.record_completion(&result);
        Ok(result)
    }
    /// Normal progress observes child exit independently of channel capacity and vice versa.
    /// Cancellation retains both the original child and partial channel state in this owner.
    pub async fn progress_or_wait(&mut self, deadline: Instant) -> Result<OwnerProgress> {
        if self.channel_read_closed {
            // EOF is a terminal transition, not a perpetually ready progress branch.
            // Close the outgoing half once, preserving partial-write/cleanup uncertainty.
            if !self.outgoing_close_attempted {
                let channel = self
                    .channel
                    .as_mut()
                    .ok_or("Original terminal channel absent")?;
                match tokio::time::timeout_at(deadline, channel.close_outgoing()).await {
                    Err(_) => return Ok(OwnerProgress::DrainPending),
                    Ok(result) => {
                        self.outgoing_close_attempted = true;
                        if result.is_err() {
                            return Ok(OwnerProgress::OutgoingCloseUnresolved);
                        }
                    }
                }
            }
            if self.exited {
                return Ok(OwnerProgress::OriginalIoRetired);
            }
        }
        if self.exited {
            let Some(channel) = &mut self.channel else {
                return Ok(OwnerProgress::OriginalIoRetired);
            };
            return match tokio::time::timeout_at(deadline, channel.progress()).await {
                Err(_) => Ok(OwnerProgress::DrainPending),
                Ok(result) => result.map(|event| self.record_channel_event(event)),
            };
        }
        let result = if !self.channel_read_closed {
            if let Some(channel) = &mut self.channel {
                tokio::select! {
                    event = channel.progress() => {
                        return event.map(|event| self.record_channel_event(event));
                    }
                    child = self.child.wait_until_exit(deadline) => child,
                }
            } else {
                self.child.wait_until_exit(deadline).await
            }
        } else {
            self.child.wait_until_exit(deadline).await
        };
        let result = result.map_err(|_| "Original subnet child wait unresolved")?;
        self.record_completion(&result);
        Ok(OwnerProgress::Child(result))
    }
    fn record_channel_event(&mut self, event: super::frontend::Progress) -> OwnerProgress {
        if matches!(event, super::frontend::Progress::ReadClosed) {
            self.channel_read_closed = true;
        }
        OwnerProgress::Channel(event)
    }
    fn record_completion(&mut self, result: &ChildCompletion) {
        if matches!(result, ChildCompletion::Exited(_)) {
            self.exited = true;
            self.request_stop();
            if let Some(channel) = &mut self.channel {
                channel.original_child_exited();
            }
        }
    }
    pub fn actual_child_exit_observed(&self) -> bool {
        self.exited
    }
    pub fn protocol_resource_closure_observed(&self) -> bool {
        // A failed local conversion never exposed a channel or encoded an Open frame.
        // Once present, the channel is never removed and retains its exact publication history.
        self.exited
            && self
                .channel
                .as_ref()
                .is_none_or(ChannelOwner::helper_closure_observed)
    }
}

/// Owned root-side bootstrap. The existing exact UID/PID/socket/namespace check precedes it.
/// This type does not register a helper entry point or execute its plan.
pub struct Invocation {
    user: InvokingUser,
    provider_pid: u32,
    role: Role,
    reader: Reader,
    writer: Writer,
    started_queued: bool,
    spec: Option<Spec>,
    failed: bool,
}
impl Invocation {
    pub fn take_inherited() -> io::Result<Self> {
        let original = crate::inherited_socket::take_subnet_socket()?;
        let (reader, writer) = split_original(original.stream, Side::Helper);
        Ok(Self {
            user: original.user,
            provider_pid: original.provider_pid,
            role: original.role,
            reader,
            writer,
            started_queued: false,
            spec: None,
            failed: false,
        })
    }
    /// Partial framing survives cancellation. The future root owner retains Invocation itself.
    pub async fn bootstrap(&mut self) -> Result<Spec> {
        if self.failed {
            return Err("Original subnet bootstrap failed".into());
        }
        if let Some(spec) = &self.spec {
            return Ok(spec.clone());
        }
        if !self.started_queued {
            self.writer
                .begin(&Frame::Started {
                    provider_pid: self.provider_pid,
                })
                .map_err(|_| "Original subnet start publication failed")?;
            self.started_queued = true;
        }
        self.writer
            .flush()
            .await
            .map_err(|_| "Original subnet start publication failed")?;
        let result = match self.reader.receive().await {
            Ok(Some(frame)) => check_bootstrap(frame, self.provider_pid, self.role),
            Ok(None) => Err("Original Provider closed before subnet bootstrap".into()),
            Err(_) => Err("Original subnet bootstrap read failed".into()),
        };
        match result {
            Ok(spec) => {
                self.spec = Some(spec.clone());
                Ok(spec)
            }
            Err(error) => {
                self.failed = true;
                Err(error)
            }
        }
    }
    /// Once-only move into the retained root executor, with all original channel state.
    pub fn into_owned_parts(self) -> Result<(InvokingUser, u32, Spec, Reader, Writer)> {
        if self.failed {
            return Err("Original subnet bootstrap failed".into());
        }
        let spec = self.spec.ok_or("Original subnet bootstrap incomplete")?;
        Ok((self.user, self.provider_pid, spec, self.reader, self.writer))
    }
}
fn check_bootstrap(frame: Frame, provider_pid: u32, role: Role) -> Result<Spec> {
    frame
        .validate()
        .map_err(|_| "Invalid original subnet bootstrap")?;
    match frame {
        Frame::Open {
            provider_pid: claimed_pid,
            fields,
        } if provider_pid != 0 && claimed_pid == provider_pid && fields.role == role => {
            Spec::new(fields)
        }
        _ => Err("Original subnet role/PID/bootstrap differs".into()),
    }
}

#[cfg(test)]
#[path = "role_tests.rs"]
mod tests;
