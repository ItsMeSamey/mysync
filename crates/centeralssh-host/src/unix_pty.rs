//! Unix PTY ownership using the existing safe async process and terminal wrappers.
//!
//! The session coordinator owns both IO halves and must return them to finish.
//! Closing all master handles performs a normal terminal hangup. Linux also
//! retains process descriptors for observed same-session members through exit.
//! macOS retains identity-bound task handles and recaptures after retirement.
//! Other Unix targets retain the original-group-only cleanup limitation.
use crate::HostConfig;
use centeral_sdk::terminal_stream::TerminalSize;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::process::ExitStatus;
#[cfg(any(test, not(any(target_os = "linux", target_os = "macos"))))]
use std::time::Duration;
use tokio::process::Child;

#[cfg(target_os = "linux")]
#[path = "linux_pty_session.rs"]
mod linux_session;

#[cfg(any(target_os = "macos", test))]
#[path = "macos_pty_session.rs"]
mod macos_session;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const HANGUP_GRACE: Duration = Duration::from_millis(500);
const MAX_TERMINAL_DIMENSION: u16 = 4096;

#[cfg(target_os = "macos")]
pub(super) fn check_available() -> io::Result<()> {
    macos_session::check_available()
}

/// Keep all three fields owned by the session, including while its IO is paused.
pub(crate) struct PtyIo {
    pub(crate) reader: pty_process::OwnedReadPty,
    pub(crate) writer: pty_process::OwnedWritePty,
    pub(crate) size: PtySizeHandle,
}

impl PtyIo {
    pub(crate) fn parts_mut(&mut self) -> PtyParts<'_> {
        PtyParts {
            reader: &mut self.reader,
            writer: &mut self.writer,
            size: &self.size,
        }
    }

    #[cfg(test)]
    pub(crate) fn eof_byte(&self) -> io::Result<u8> {
        self.size.eof_byte()
    }
}

pub(crate) struct PtyParts<'a> {
    pub(crate) reader: &'a mut pty_process::OwnedReadPty,
    pub(crate) writer: &'a mut pty_process::OwnedWritePty,
    pub(crate) size: &'a PtySizeHandle,
}

pub(crate) struct PtySizeHandle {
    master: OwnedFd,
}

impl PtySizeHandle {
    /// Resolve one explicit EOF-key event using the terminal's current settings.
    /// It is not a pipe half-close: pending canonical input may be delivered
    /// instead of ending the slave read. Raw mode has no terminal EOF key.
    pub(crate) fn eof_byte(&self) -> io::Result<u8> {
        let settings = rustix::termios::tcgetattr(&self.master)?;
        if !settings
            .local_modes
            .contains(rustix::termios::LocalModes::ICANON)
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the terminal is not in canonical input mode",
            ));
        }
        let byte = settings.special_codes[rustix::termios::SpecialCodeIndex::VEOF];
        // Linux and BSD-derived systems use different disabled values. Refuse
        // both reserved values rather than inject a byte with uncertain meaning.
        if byte == 0 || byte == u8::MAX {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the terminal EOF key is disabled or uses a reserved value",
            ));
        }
        Ok(byte)
    }

    pub(crate) fn resize(&self, size: TerminalSize) -> io::Result<()> {
        validate_size(&size)?;
        rustix::termios::tcsetwinsize(
            &self.master,
            rustix::termios::Winsize {
                ws_row: size.rows,
                ws_col: size.columns,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .map_err(Into::into)
    }
}

/// Only this owner may reap the shell. The IO owner may observe its exit.
pub(crate) struct OwnedPtyProcess {
    child: Child,
    leader: rustix::process::Pid,
    changed: tokio::signal::unix::Signal,
    authority_valid: bool,
    group_terminated: bool,
    masters_closed: bool,
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    hangup_attempted: bool,
    #[cfg(target_os = "linux")]
    session: linux_session::SessionMembers,
    #[cfg(target_os = "macos")]
    session: macos_session::SessionMembers,
    final_wait_started: bool,
    exit_status: Option<ExitStatus>,
}

impl OwnedPtyProcess {
    pub(crate) fn spawn(config: &HostConfig, size: TerminalSize) -> io::Result<(Self, PtyIo)> {
        validate_size(&size)?;
        #[cfg(target_os = "linux")]
        linux_session::check_available()?;
        #[cfg(target_os = "macos")]
        macos_session::check_available()?;
        // Register before spawning, so immediate child exit cannot lose its wakeup.
        let changed = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
        let (pty, pts) = pty_process::open().map_err(pty_error)?;
        pty.resize(pty_process::Size::new(size.rows, size.columns))
            .map_err(pty_error)?;
        // This safe duplicate supports resize while the two async IO halves are
        // independently borrowed. It is included in the final master closure.
        let master = pty.as_fd().try_clone_to_owned()?;
        let mut command = pty_process::Command::new(&config.program)
            .args(&config.arguments)
            .env("TERM", "xterm-256color")
            .env("CENTERALSSH", "1")
            .kill_on_drop(false);
        if let Some(path) = &config.working_directory {
            command = command.current_dir(path);
        }
        // The wrapper establishes a new session and this PTY as its controlling
        // terminal. No remote frame selects the executable or its arguments.
        let child = command.spawn(pts).map_err(pty_error)?;
        let leader = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(rustix::process::Pid::from_raw)
            .expect("a newly spawned, unreaped child has a positive platform PID");
        let (reader, writer) = pty.into_split();
        Ok((
            Self {
                child,
                leader,
                changed,
                authority_valid: true,
                group_terminated: false,
                masters_closed: false,
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                hangup_attempted: false,
                #[cfg(target_os = "linux")]
                session: linux_session::SessionMembers::new(leader),
                #[cfg(target_os = "macos")]
                session: macos_session::SessionMembers::new(leader),
                final_wait_started: false,
                exit_status: None,
            },
            PtyIo {
                reader,
                writer,
                size: PtySizeHandle { master },
            },
        ))
    }

    /// Observe the leader without consuming its process-group identity.
    pub(crate) async fn leader_exited(&mut self) -> io::Result<()> {
        use rustix::process::{WaitId, WaitIdOptions, waitid};
        use std::task::Poll;

        if self.exit_status.is_some() {
            return Ok(());
        }
        if self.final_wait_started || !self.authority_valid {
            return Err(io::Error::other(
                "owned shell exit observation is no longer available",
            ));
        }
        std::future::poll_fn(|cx| {
            loop {
                let pending = match self.changed.poll_recv(cx) {
                    Poll::Pending => true,
                    Poll::Ready(Some(())) => false,
                    Poll::Ready(None) => {
                        return Poll::Ready(Err(io::Error::other("child signal stream closed")));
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
                        self.authority_valid = false;
                        return Poll::Ready(Err(error.into()));
                    }
                    Err(error) => return Poll::Ready(Err(error.into())),
                }
                if pending {
                    return Poll::Pending;
                }
            }
        })
        .await
    }

    /// Request termination while preserving masters for the accepted-output drain.
    /// Linux and macOS retain same-session identities and request HUP before
    /// bounded escalation. Other Unix targets retain original-group-only cleanup.
    pub(crate) fn terminate_container(&mut self) -> io::Result<()> {
        if self.group_terminated {
            return Ok(());
        }
        if !self.authority_valid || self.final_wait_started {
            return Err(io::Error::other(
                "owned shell process-group authority was lost before cleanup",
            ));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.session.request_hup()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            match rustix::process::kill_process_group(self.leader, rustix::process::Signal::KILL) {
                Ok(()) => {}
                Err(error) if error == rustix::io::Errno::SRCH => {}
                Err(error) => return Err(error.into()),
            }
            self.group_terminated = true;
            Ok(())
        }
    }

    /// Finish only after the coordinator permanently closes its data/control IO
    /// futures. Keep this owner on failure; retry_finish may retry a failed
    /// termination, but never begins a second final wait. The wait future itself
    /// must be retained to completion. Dropping the owner is not cleanup success.
    pub(crate) async fn finish(&mut self, io: PtyIo) -> io::Result<ExitStatus> {
        if self.masters_closed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "terminal IO was already closed; use retry_finish",
            ));
        }
        // No newline or VEOF is injected during cancellation. PTYs do not have
        // socket-style write-half close; an explicit terminal EOF is user input.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let requested = self.terminate_container();
        drop(io);
        self.masters_closed = true;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        requested?;
        self.retry_finish().await
    }

    /// Retry cleanup after a pre-wait failure without surrendering the owned,
    /// unreaped leader. The caller keeps the owner and the error visible.
    pub(crate) async fn retry_finish(&mut self) -> io::Result<ExitStatus> {
        if !self.masters_closed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "terminal IO must close before process cleanup",
            ));
        }
        if let Some(status) = self.exit_status {
            return Ok(status);
        }
        if self.final_wait_started {
            return Err(io::Error::other(
                "the terminal's final child wait did not complete successfully",
            ));
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        if !self.hangup_attempted {
            self.hangup_attempted = true;
            match tokio::time::timeout(HANGUP_GRACE, self.leader_exited()).await {
                Ok(result) => result?,
                Err(_) => {}
            }
        }
        self.terminate_container()?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.session.finish().await?;
            self.group_terminated = true;
        }
        self.final_wait_started = true;
        self.authority_valid = false;
        // Linux and macOS observed retained-session quiescence before this single
        // wait; only this leader is reaped here. Other Unix targets retain the
        // original-group guarantee plus normal terminal/shell hangup behavior.
        let status = self.child.wait().await?;
        self.exit_status = Some(status);
        Ok(status)
    }
}

impl Drop for OwnedPtyProcess {
    fn drop(&mut self) {
        if self.authority_valid && !self.group_terminated && !self.final_wait_started {
            // Best-effort fallback only; the normal owner calls finish and joins.
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            self.session.best_effort_kill();
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let _ = self.terminate_container();
        }
    }
}

fn validate_size(size: &TerminalSize) -> io::Result<()> {
    if size.rows == 0
        || size.columns == 0
        || size.rows > MAX_TERMINAL_DIMENSION
        || size.columns > MAX_TERMINAL_DIMENSION
    {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "terminal dimensions must be between 1 and 4096",
        ))
    } else {
        Ok(())
    }
}

fn pty_error(error: pty_process::Error) -> io::Error {
    match error {
        pty_process::Error::Io(error) => error,
        pty_process::Error::Rustix(error) => error.into(),
        error => io::Error::other(error.to_string()),
    }
}

#[cfg(test)]
#[path = "unix_pty_tests.rs"]
mod tests;
