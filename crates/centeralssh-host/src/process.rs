//! Safe application-facing ownership of one shell process container.
use process_wrap::tokio::{ChildWrapper, CommandWrap};
#[cfg(windows)]
use process_wrap::tokio::{CreationFlags, KillOnDrop};
use std::io;
use std::process::{ExitStatus, Stdio};
use tokio::process::{ChildStdin, Command};

#[cfg(unix)]
pub(crate) type ShellOutput = tokio::net::unix::pipe::Receiver;
#[cfg(windows)]
pub(crate) type ShellOutput = tokio::net::windows::named_pipe::NamedPipeServer;

/// The outer wrapper is retained until final cleanup; never unwrap its owned Job.
pub(crate) struct OwnedProcess {
    child: Box<dyn ChildWrapper>,
    terminated: bool,
    authority_valid: bool,
    final_wait_started: bool,
    #[cfg(unix)]
    leader: rustix::process::Pid,
    #[cfg(unix)]
    changed: tokio::signal::unix::Signal,
}

#[derive(Debug)]
pub(crate) enum SpawnError {
    Settled(io::Error),
    Unresolved(io::Error),
}

impl OwnedProcess {
    pub(crate) async fn spawn(mut command: Command) -> Result<(Self, ShellOutput), SpawnError> {
        // Register before spawning/probing so an immediate exit cannot lose its wakeup.
        #[cfg(unix)]
        let changed = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())
            .map_err(SpawnError::Settled)?;
        let output = configure_output(&mut command)
            .await
            .map_err(SpawnError::Settled)?;
        command
            .env("TERM", "xterm-256color")
            .env("CENTERALSSH", "1")
            .stdin(Stdio::piped());
        let mut wrapped = CommandWrap::from(command);
        // Unix Drop is guarded by unreaped-leader authority, including ECHILD.
        // Windows keeps actual handles and needs its Job kill-on-close flag.
        #[cfg(windows)]
        {
            // CREATE_NO_WINDOW creates a private console without a visible window.
            // Use the wrapper so JobObject preserves this flag while temporarily
            // adding CREATE_SUSPENDED for assignment before the shell can execute.
            let mut flags = CreationFlags(Default::default());
            flags.0.0 = 0x0800_0000; // CREATE_NO_WINDOW
            wrapped.wrap(flags);
            wrapped.wrap(KillOnDrop);
        }
        #[cfg(unix)]
        wrapped.wrap(process_wrap::tokio::ProcessSession);
        #[cfg(windows)]
        wrapped.wrap(process_wrap::tokio::JobObject);
        let child = wrapped.spawn();
        // Command retains custom Stdio handles for reuse. Release those writers now.
        drop(wrapped);
        // Tokio may fail registering stdio or a reaper after creating the child.
        // Windows Job setup can also fail after process creation.
        let child = child.map_err(SpawnError::Unresolved)?;
        #[cfg(unix)]
        let leader = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(rustix::process::Pid::from_raw)
            .expect("a newly spawned, unreaped child has a positive platform PID");
        Ok((
            Self {
                child,
                terminated: false,
                authority_valid: true,
                final_wait_started: false,
                #[cfg(unix)]
                leader,
                #[cfg(unix)]
                changed,
            },
            output,
        ))
    }

    pub(crate) fn take_stdin(&mut self) -> io::Result<ChildStdin> {
        self.child
            .stdin()
            .take()
            .ok_or_else(|| io::Error::other("the owned shell has no stdin pipe"))
    }

    /// Observe leader exit without consuming Unix process-group authority or a Job packet.
    pub(crate) async fn leader_exited(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        {
            use rustix::process::{WaitId, WaitIdOptions, waitid};
            use std::task::Poll;
            std::future::poll_fn(|cx| {
                loop {
                    // Register this task before probing, as Tokio's own child reaper does.
                    let pending = match self.changed.poll_recv(cx) {
                        Poll::Pending => true,
                        Poll::Ready(Some(())) => false,
                        Poll::Ready(None) => {
                            return Poll::Ready(Err(io::Error::other(
                                "child signal stream closed",
                            )));
                        }
                    };
                    match waitid(
                        WaitId::Pid(self.leader),
                        WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
                    ) {
                        Ok(Some(_)) => return Poll::Ready(Ok(())),
                        Ok(None) => {}
                        Err(error) if error == rustix::io::Errno::INTR => continue,
                        Err(error) if error == rustix::io::Errno::CHILD => {
                            // Unexpected external reaping has destroyed numeric group authority.
                            self.authority_valid = false;
                            return Poll::Ready(Err(error.into()));
                        }
                        Err(error) => return Poll::Ready(Err(error.into())),
                    }
                    if pending {
                        return Poll::Pending;
                    }
                    // An unrelated/coalesced SIGCHLD is a wake-up hint, never exit evidence.
                }
            })
            .await
        }
        #[cfg(windows)]
        {
            // Exactly one JobObject child wrapper surrounds the native leader.
            // JobObjectChild::try_wait consumes its completion port and must NEVER
            // be used here. This inner wait leaves the outer Job handle untouched.
            self.child.inner_mut().wait().await.map(|_| ())
        }
    }

    /// Called while the original Unix leader remains unreaped, or the Job is retained.
    pub(crate) fn terminate_container(&mut self) -> io::Result<()> {
        if self.terminated {
            return Ok(());
        }
        if !self.authority_valid {
            return Err(io::Error::other(
                "owned process-group authority was lost before cleanup",
            ));
        }
        match self.child.start_kill() {
            Ok(()) => {}
            #[cfg(unix)]
            Err(error) if error.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) => {}
            Err(error) => return Err(error),
        }
        self.terminated = true;
        Ok(())
    }

    /// Retain this one final future through completion; never cancel and retry it.
    /// A failed wait is terminal uncertainty, not a cached leader-status success.
    pub(crate) async fn finish(&mut self) -> io::Result<ExitStatus> {
        if !self.terminated || self.final_wait_started {
            return Err(io::Error::other(
                "owned process final wait requires one completed termination request",
            ));
        }
        self.final_wait_started = true;
        #[cfg(unix)]
        {
            // No group operation after reaping/releasing its leader's numeric identity.
            // Grandchildren are not our waitable children; we do not claim to reap them.
            self.child.inner_mut().wait().await
        }
        #[cfg(windows)]
        {
            // Patched JobObject wait requires ACTIVE_PROCESS_ZERO. Neither ordinary
            // leader exit nor a nonterminal completion packet is accepted as cleanup.
            self.child.wait().await
        }
    }
}

impl Drop for OwnedProcess {
    fn drop(&mut self) {
        if self.authority_valid && !self.terminated {
            // Synchronous containment before the child/Job owner can be dropped.
            // This fallback never produces CleanupComplete or a successful stop result.
            let _ = self.child.start_kill();
        }
    }
}

#[cfg(unix)]
async fn configure_output(command: &mut Command) -> io::Result<ShellOutput> {
    let (reader, writer) = std::io::pipe()?;
    let output = tokio::net::unix::pipe::Receiver::from_owned_fd(reader.into())?;
    command.stdout(writer.try_clone()?).stderr(writer);
    Ok(output)
}

#[cfg(windows)]
async fn configure_output(command: &mut Command) -> io::Result<ShellOutput> {
    use std::os::windows::fs::OpenOptionsExt;
    use tokio::net::windows::named_pipe::ServerOptions;
    let name = output_pipe_name();
    let output = ServerOptions::new()
        .access_inbound(true)
        .access_outbound(false)
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .max_instances(1)
        .create(&name)?;
    let writer = std::fs::OpenOptions::new()
        .write(true)
        .share_mode(0)
        .security_qos_flags(0x0001_0000)
        .open(&name)?;
    output.connect().await?;
    command.stdout(writer.try_clone()?).stderr(writer);
    Ok(output)
}

#[cfg(windows)]
fn output_pipe_name() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_PIPE: AtomicU64 = AtomicU64::new(0);
    let sequence = NEXT_PIPE.fetch_add(1, Ordering::Relaxed);
    let process = std::process::id();
    let random = RandomState::new();
    let suffix = |tag: u64| {
        let mut hasher = random.build_hasher();
        hasher.write_u32(process);
        hasher.write_u64(sequence);
        hasher.write_u64(tag);
        hasher.finish()
    };
    format!(
        r"\\.\pipe\centeralssh-output-{process}-{sequence}-{:016x}{:016x}",
        suffix(0),
        suffix(1)
    )
}
