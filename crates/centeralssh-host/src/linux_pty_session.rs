//! Linux cleanup of ordinary processes in this owned terminal session.
//!
//! The unreaped shell pins its session ID. A pidfd is opened before querying the
//! numeric PID's SID. If the numeric PID is reused between those operations, the
//! opened handle already refers to an exited process and cannot signal its
//! replacement. Every signal below uses a retained handle, never a numeric PID.
//! Repeated /proc scans observe session quiescence; they are not an atomic fork
//! barrier or a claim to contain processes which deliberately leave the session.
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, PidfdFlags, Signal, getsid, pidfd_open, pidfd_send_signal};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::time::Duration;
use tokio::io::{Interest, unix::AsyncFd};
use tokio::time::Instant;

const HUP_GRACE: Duration = Duration::from_millis(500);
const EXIT_WAIT: Duration = Duration::from_secs(2);
const MAX_CLEANUP_SCANS: usize = 16;

pub(super) fn check_available() -> io::Result<()> {
    // Check required facilities before the host creates a shell. This probe
    // owns only a descriptor for the current process and sends no signal.
    let fd = pidfd_open(rustix::process::getpid(), PidfdFlags::empty())?;
    let _ = pidfd_exited(fd.as_fd())?;
    let registered =
        AsyncFd::try_with_interest(fd, Interest::READABLE).map_err(|error| error.into_parts().1)?;
    drop(registered);
    let mut entries = std::fs::read_dir("/proc")?;
    if let Some(entry) = entries.next() {
        entry?;
    }
    Ok(())
}

enum MemberFd {
    Plain(OwnedFd),
    Registered(AsyncFd<OwnedFd>),
}

struct Member {
    pid: Pid,
    fd: Option<MemberFd>,
    hup_requested: bool,
}

impl Member {
    fn descriptor(&self) -> BorrowedFd<'_> {
        match self.fd.as_ref().expect("member descriptor is retained") {
            MemberFd::Plain(fd) => fd.as_fd(),
            MemberFd::Registered(fd) => fd.get_ref().as_fd(),
        }
    }

    fn exited(&self) -> io::Result<bool> {
        pidfd_exited(self.descriptor())
    }

    fn signal(&self, signal: Signal) -> io::Result<()> {
        if self.exited()? {
            return Ok(());
        }
        match pidfd_send_signal(self.descriptor(), signal) {
            Ok(()) => Ok(()),
            Err(error) if error == rustix::io::Errno::SRCH => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn register(&mut self) -> io::Result<()> {
        if matches!(self.fd.as_ref(), Some(MemberFd::Registered(_))) {
            return Ok(());
        }
        let Some(MemberFd::Plain(fd)) = self.fd.take() else {
            unreachable!("member registration retains exactly one descriptor");
        };
        match AsyncFd::try_with_interest(fd, Interest::READABLE) {
            Ok(fd) => {
                self.fd = Some(MemberFd::Registered(fd));
                Ok(())
            }
            Err(error) => {
                let (fd, error) = error.into_parts();
                self.fd = Some(MemberFd::Plain(fd));
                Err(error)
            }
        }
    }

    async fn wait_exited(&mut self) -> io::Result<()> {
        if self.exited()? {
            return Ok(());
        }
        self.register()?;
        let Some(MemberFd::Registered(fd)) = self.fd.as_ref() else {
            unreachable!("member registration completed");
        };
        loop {
            if pidfd_exited(fd.get_ref().as_fd())? {
                return Ok(());
            }
            let mut ready = fd.readable().await?;
            // AsyncFd permits spurious readiness; a pidfd cannot be read.
            if pidfd_exited(fd.get_ref().as_fd())? {
                return Ok(());
            }
            ready.clear_ready();
        }
    }
}

pub(super) fn pidfd_exited(fd: BorrowedFd<'_>) -> io::Result<bool> {
    let mut descriptors = [PollFd::new(&fd, PollFlags::IN)];
    loop {
        match poll(
            &mut descriptors,
            Some(&Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            }),
        ) {
            Ok(_) => break,
            Err(error) if error == rustix::io::Errno::INTR => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let flags = descriptors[0].revents();
    if flags.intersects(PollFlags::ERR | PollFlags::NVAL) {
        return Err(io::Error::other("owned process exit descriptor failed"));
    }
    Ok(flags.intersects(PollFlags::IN | PollFlags::HUP))
}

pub(super) struct SessionMembers {
    session: Pid,
    members: Vec<Member>,
    grace_deadline: Option<Instant>,
}

impl SessionMembers {
    pub(super) fn new(session: Pid) -> Self {
        Self {
            session,
            members: Vec::new(),
            grace_deadline: None,
        }
    }

    fn capture(&mut self) -> io::Result<()> {
        // Keep each positively identified member immediately. An error later in
        // the scan cannot discard earlier ownership or imply an empty session.
        for entry in std::fs::read_dir("/proc")? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(pid) = name
                .to_str()
                .and_then(|text| text.parse::<i32>().ok())
                .and_then(Pid::from_raw)
            else {
                continue;
            };
            let fd = match pidfd_open(pid, PidfdFlags::empty()) {
                Ok(fd) => fd,
                Err(error) if error == rustix::io::Errno::SRCH => continue,
                Err(error) => return Err(error.into()),
            };
            let session = match getsid(Some(pid)) {
                Ok(session) => session,
                Err(error) if error == rustix::io::Errno::SRCH => continue,
                Err(error) => return Err(error.into()),
            };
            if session != self.session {
                continue;
            }
            // Retain before any fallible readiness/dedup work: once verified,
            // an error must not throw away this process capability.
            let new_index = self.members.len();
            self.members.push(Member {
                pid,
                fd: Some(MemberFd::Plain(fd)),
                hup_requested: false,
            });
            if self.members[new_index].exited()? {
                self.members.pop();
                continue;
            }
            // Dedup only against a still-live retained handle. A settled numeric
            // PID is allowed to represent a newly created member on a later scan.
            let mut already_owned = false;
            for member in &self.members[..new_index] {
                if member.pid == pid && !member.exited()? {
                    already_owned = true;
                    break;
                }
            }
            if already_owned {
                self.members.pop();
            }
        }
        Ok(())
    }

    fn signal_hup(&mut self) -> io::Result<()> {
        let mut first_error = None;
        for member in &mut self.members {
            if member.hup_requested {
                continue;
            }
            match member.signal(Signal::HUP) {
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
            if let Err(error) = member.signal(Signal::KILL)
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub(super) fn request_hup(&mut self) -> io::Result<()> {
        // Release only positively exited handles before allocating again. This
        // lets a retry recover from a prior partial scan's descriptor pressure.
        let captured = self.discard_exited().and_then(|()| self.capture());
        let signaled = self.signal_hup();
        // Start after the initial HUP batch, not before a potentially slow scan.
        // Later retries keep the same deadline rather than extending cleanup.
        self.grace_deadline
            .get_or_insert_with(|| Instant::now() + HUP_GRACE);
        captured.and(signaled)
    }

    async fn wait_members(&mut self) -> io::Result<()> {
        for member in &mut self.members {
            member.wait_exited().await?;
        }
        Ok(())
    }

    fn discard_exited(&mut self) -> io::Result<()> {
        let mut index = 0;
        while index < self.members.len() {
            if self.members[index].exited()? {
                self.members.swap_remove(index);
            } else {
                index += 1;
            }
        }
        Ok(())
    }

    pub(super) async fn finish(&mut self) -> io::Result<()> {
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
                        "owned terminal session processes have not exited",
                    )
                })??;
            self.discard_exited()?;
            self.capture()?;
            if self.members.is_empty() {
                // A second complete observation after yielding reduces races
                // with ordinary children created during the preceding scan.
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

    pub(super) fn best_effort_kill(&mut self) {
        // Drop cannot prove closure. Preserve normal explicit retry ownership;
        // this fallback only requests termination through already verified FDs.
        let _ = self.discard_exited();
        let _ = self.capture();
        let _ = self.signal_kill();
    }
}

#[cfg(test)]
#[path = "linux_pty_session_tests.rs"]
mod tests;
