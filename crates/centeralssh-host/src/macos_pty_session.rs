//! Identity-retaining cleanup for ordinary members of an owned macOS PTY session.
//!
//! The shell remains unreaped while this controller is alive, pinning its SID.
//! Native handles may retire across exec, so retirement is not called process
//! exit: every retired set is followed by fresh session capture before closure.
//! Repeated observations are not an atomic fork barrier or session containment.
use std::io;
use std::time::Duration;
use tokio::time::Instant;

const HUP_GRACE: Duration = Duration::from_millis(500);
const EXIT_WAIT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_CLEANUP_SCANS: usize = 16;

/// The native backend owns identity-bound capabilities; numeric PIDs only select
/// candidates. A coarse SID filter is permitted, but grants no signal authority.
/// Denied/unknown observations must return errors, never absent/retired values.
trait Backend {
    type Handle;
    type Identity: Copy + Eq;

    fn candidates(&self) -> io::Result<Vec<i32>>;
    fn capture(&self, pid: i32) -> io::Result<Option<Self::Handle>>;
    fn identity(&self, handle: &Self::Handle) -> Self::Identity;
    fn session(&self, handle: &Self::Handle) -> io::Result<Option<i32>>;
    fn retired(&self, handle: &Self::Handle) -> io::Result<bool>;
    fn hup(&self, handle: &Self::Handle) -> io::Result<()>;
    fn kill(&self, handle: &Self::Handle) -> io::Result<()>;
}

struct Member<H> {
    handle: H,
    verified: bool,
    hup_requested: bool,
}

struct Controller<B: Backend> {
    backend: B,
    session: i32,
    members: Vec<Member<B::Handle>>,
    grace_deadline: Option<Instant>,
}

impl<B: Backend> Controller<B> {
    fn new(backend: B, session: i32) -> Self {
        Self {
            backend,
            session,
            members: Vec::new(),
            grace_deadline: None,
        }
    }

    /// Verify one retained candidate. An uncertain lookup retains the handle and
    /// returns an error; it can neither be signaled nor count as empty-session
    /// evidence. The result says whether the entry remains at this index.
    fn verify(&mut self, index: usize) -> io::Result<bool> {
        if self.members[index].verified {
            return Ok(true);
        }
        match self.backend.session(&self.members[index].handle)? {
            Some(session) if session == self.session => {
                self.members[index].verified = true;
                Ok(true)
            }
            Some(_) => {
                self.members.swap_remove(index);
                Ok(false)
            }
            None if self.backend.retired(&self.members[index].handle)? => {
                self.members.swap_remove(index);
                Ok(false)
            }
            None => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "captured terminal member identity has no settled session",
            )),
        }
    }

    fn verify_pending(&mut self) -> io::Result<()> {
        let mut index = 0;
        while index < self.members.len() {
            if self.verify(index)? {
                index += 1;
            }
        }
        Ok(())
    }

    fn capture(&mut self) -> io::Result<()> {
        self.verify_pending()?;
        for pid in self.backend.candidates()? {
            let Some(handle) = self.backend.capture(pid)? else {
                continue;
            };
            // Ownership precedes every fallible lookup. Later scan failures
            // cannot discard verified or still-uncertain captured capabilities.
            let new_index = self.members.len();
            self.members.push(Member {
                handle,
                verified: false,
                hup_requested: false,
            });
            if !self.verify(new_index)? {
                continue;
            }
            if self.backend.retired(&self.members[new_index].handle)? {
                self.members.pop();
                continue;
            }
            let identity = self.backend.identity(&self.members[new_index].handle);
            let mut duplicate = false;
            for member in &self.members[..new_index] {
                if self.backend.identity(&member.handle) == identity
                    && !self.backend.retired(&member.handle)?
                {
                    duplicate = true;
                    break;
                }
            }
            if duplicate {
                self.members.pop();
            }
        }
        Ok(())
    }

    fn discard_retired(&mut self) -> io::Result<()> {
        let mut index = 0;
        while index < self.members.len() {
            if self.backend.retired(&self.members[index].handle)? {
                self.members.swap_remove(index);
            } else {
                index += 1;
            }
        }
        Ok(())
    }

    fn signal_hup(&mut self) -> io::Result<()> {
        let mut first_error = None;
        for member in &mut self.members {
            if !member.verified || member.hup_requested {
                continue;
            }
            let result = self.backend.retired(&member.handle).and_then(|retired| {
                if retired {
                    Ok(())
                } else {
                    self.backend.hup(&member.handle)
                }
            });
            match result {
                Ok(()) => member.hup_requested = true,
                Err(error) if first_error.is_none() => first_error = Some(error),
                Err(_) => {}
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn signal_kill(&self) -> io::Result<()> {
        let mut first_error = None;
        for member in &self.members {
            if !member.verified {
                continue;
            }
            let result = self.backend.retired(&member.handle).and_then(|retired| {
                if retired {
                    Ok(())
                } else {
                    self.backend.kill(&member.handle)
                }
            });
            if let Err(error) = result
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn request_hup(&mut self) -> io::Result<()> {
        let captured = self.discard_retired().and_then(|()| self.capture());
        // A later observation failure does not prevent already verified members
        // receiving the original request. Both errors leave all owners retained.
        let signaled = self.signal_hup();
        self.grace_deadline
            .get_or_insert_with(|| Instant::now() + HUP_GRACE);
        captured.and(signaled)
    }

    async fn wait_members(&self) -> io::Result<()> {
        loop {
            let mut all_retired = true;
            for member in &self.members {
                if !self.backend.retired(&member.handle)? {
                    all_retired = false;
                }
            }
            if all_retired {
                return Ok(());
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    async fn finish(&mut self) -> io::Result<()> {
        for _ in 0..MAX_CLEANUP_SCANS {
            self.request_hup()?;
            let grace = self.grace_deadline.expect("HUP deadline retained");
            if Instant::now() < grace
                && let Ok(result) = tokio::time::timeout_at(grace, self.wait_members()).await
            {
                result?;
            }
            self.signal_kill()?;
            tokio::time::timeout(EXIT_WAIT, self.wait_members())
                .await
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        "owned terminal member identities have not retired",
                    )
                })??;
            self.discard_retired()?;
            self.capture()?;
            if self.members.is_empty() {
                // Task retirement can accompany ordinary exec. Fresh captures,
                // including this second complete observation after yielding,
                // must find any replacement token before leader wait is allowed.
                tokio::task::yield_now().await;
                self.capture()?;
                if self.members.is_empty() {
                    return Ok(());
                }
            }
        }
        Err(io::Error::other(
            "owned terminal session did not reach observed quiescence",
        ))
    }

    fn best_effort_kill(&mut self) {
        // Drop is not closure evidence. Only exact, verified handles are used.
        let _ = self.discard_retired();
        let _ = self.capture();
        let _ = self.signal_kill();
    }
}

#[cfg(target_os = "macos")]
mod native {
    use super::{Backend, Controller};
    use process_wrap::macos_process::{RetainedProcess, session_candidates};
    use rustix::process::{Pid, getpid, getsid};
    use std::io;

    struct NativeBackend {
        session: i32,
    }

    impl Backend for NativeBackend {
        type Handle = RetainedProcess;
        type Identity = [u32; 2];

        fn candidates(&self) -> io::Result<Vec<i32>> {
            session_candidates(self.session)
        }

        fn capture(&self, pid: i32) -> io::Result<Option<Self::Handle>> {
            RetainedProcess::capture(pid)
        }

        fn identity(&self, handle: &Self::Handle) -> Self::Identity {
            handle.identity()
        }

        fn session(&self, handle: &Self::Handle) -> io::Result<Option<i32>> {
            handle.session()
        }

        fn retired(&self, handle: &Self::Handle) -> io::Result<bool> {
            handle.retired()
        }

        fn hup(&self, handle: &Self::Handle) -> io::Result<()> {
            handle.hangup()
        }

        fn kill(&self, handle: &Self::Handle) -> io::Result<()> {
            handle.kill()
        }
    }

    pub(crate) fn check_available() -> io::Result<()> {
        process_wrap::macos_process::check_available()?;
        // Own-process observation checks the acquisition/enumeration path before
        // a shell is created. No signal is sent and no permission is changed.
        // Child-specific access can still fail and remains a cleanup error.
        let pid = getpid();
        let session = getsid(Some(pid))?.as_raw_nonzero().get();
        let handle = RetainedProcess::capture(pid.as_raw_nonzero().get())?
            .ok_or_else(|| io::Error::other("current task identity was unavailable"))?;
        if handle.retired()? || handle.session()? != Some(session) {
            return Err(io::Error::other("current task identity was not stable"));
        }
        let _ = session_candidates(session)?;
        Ok(())
    }

    pub(crate) struct SessionMembers(Controller<NativeBackend>);

    impl SessionMembers {
        pub(crate) fn new(session: Pid) -> Self {
            let session = session.as_raw_nonzero().get();
            Self(Controller::new(NativeBackend { session }, session))
        }

        pub(crate) fn request_hup(&mut self) -> io::Result<()> {
            self.0.request_hup()
        }

        pub(crate) async fn finish(&mut self) -> io::Result<()> {
            self.0.finish().await
        }

        pub(crate) fn best_effort_kill(&mut self) {
            self.0.best_effort_kill();
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) use native::{SessionMembers, check_available};

#[cfg(test)]
#[path = "macos_pty_session_tests.rs"]
mod tests;
