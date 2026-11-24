//! Unprivileged frontend launcher candidate. Nothing invokes this function automatically.
#![forbid(unsafe_code)]

use crate::protocol::{Access, HELPER_PATH, PKEXEC_PATH};
use std::fs;
use std::io;
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::Duration;
use tokio::time::Instant;
mod capabilities;
pub(crate) use capabilities::NameAliases;

#[must_use = "retain this owner until actual child exit; Pending cancellation still owns a live child"]
pub struct HelperChild {
    process: Child,
    packets: Option<UnixStream>,
    birth: Option<u64>,
    protocol_started: bool,
}

#[derive(Debug)]
#[must_use = "Pending means keep HelperChild and continue ordinary closure; it is not an exit receipt"]
pub enum ChildCompletion {
    Exited(ExitStatus),
    Pending { pid: u32, reason: &'static str },
}

impl HelperChild {
    /// Conservatively treats handing out the socket as possible Open/Activate dispatch.
    /// From this point cancellation can only use ordinary protocol/EOF and wait, never kill.
    pub fn take_transport(&mut self) -> io::Result<UnixStream> {
        let socket = self
            .packets
            .take()
            .ok_or_else(|| io::Error::other("Helper transport already handed out"))?;
        self.protocol_started = true;
        Ok(socket)
    }
    pub fn process_id(&self) -> u32 {
        self.process.id()
    }
    pub fn process_birth(&self) -> Option<u64> {
        self.birth
    }

    /// Only for the consent phase, before any caller could send an Open frame. This API affects
    /// exactly the owned child, never polkit agents, groups, command hosts or shared infrastructure.
    pub async fn cancel_before_protocol(
        &mut self,
        deadline: Instant,
    ) -> io::Result<ChildCompletion> {
        if self.protocol_started {
            return Err(io::Error::other(
                "Use ordinary VPN Close after transport handoff",
            ));
        }
        if let Some(socket) = self.packets.take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        if let Some(status) = self.process.try_wait()? {
            return Ok(ChildCompletion::Exited(status));
        }
        let Some(birth) = self.birth else {
            return Ok(ChildCompletion::Pending {
                pid: self.process.id(),
                reason: "Original child birth was not observed",
            });
        };
        if process_birth(self.process.id())? != Some(birth) {
            return Ok(ChildCompletion::Pending {
                pid: self.process.id(),
                reason: "Child identity needs reconciliation",
            });
        }
        // No Open could have been written. If already exec'ed as a privileged helper and signaling
        // is denied, retain this owner and ordinary EOF/wait; never escalate to terminate it.
        if self.process.kill().is_err() {
            if let Some(status) = self.process.try_wait()? {
                return Ok(ChildCompletion::Exited(status));
            }
            return Ok(ChildCompletion::Pending {
                pid: self.process.id(),
                reason: "Exact child could not be cancelled; EOF/wait remains pending",
            });
        }
        self.wait_until_exit(deadline).await
    }

    /// Child exit is separate from the helper's Closed receipt; callers must retain both results.
    /// A deadline does not kill or discard the child and must not be reported as successful cleanup.
    pub async fn wait_until_exit(&mut self, deadline: Instant) -> io::Result<ChildCompletion> {
        loop {
            if let Some(status) = self.process.try_wait()? {
                return Ok(ChildCompletion::Exited(status));
            }
            if Instant::now() >= deadline {
                return Ok(ChildCompletion::Pending {
                    pid: self.process.id(),
                    reason: "Child exit remains unobserved",
                });
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

// Owned subprocess fixtures exercise original-child waits without launching the installed helper.
#[cfg(test)]
pub(crate) fn owned_subnet_test_child(process: Child, packets: UnixStream) -> HelperChild {
    let birth = process_birth(process.id()).ok().flatten();
    HelperChild {
        process,
        packets: Some(packets),
        birth,
        protocol_started: false,
    }
}
#[cfg(test)]
impl HelperChild {
    pub(crate) fn join_subnet_test_child(&mut self) -> io::Result<ExitStatus> {
        self.process.wait()
    }
}

/// The UI must describe the chosen access scope before this ordinary polkit request.
/// GUI/account/Provider process remains unprivileged. No shell or user-selected executable/FD.
pub fn launch_with_ordinary_consent(access: Access) -> io::Result<HelperChild> {
    launch_fixed_role(access.argument())
}
/// Recovery is a separate fixed polkit action; it cannot allocate or activate a lease.
pub fn launch_recovery_with_ordinary_consent() -> io::Result<HelperChild> {
    launch_fixed_role(crate::host_recovery_protocol::ARGUMENT)
}
/// Exact mesh-host role only. Caller describes host-only scope before ordinary polkit consent.
pub(crate) fn launch_mesh_with_ordinary_consent() -> io::Result<(HelperChild, Option<NameAliases>)>
{
    let aliases = NameAliases::capture();
    let child = launch_fixed_role(crate::mesh_helper::ARGUMENT)?;
    Ok((child, aliases))
}
/// Exact subnet role only; ordinary consent must describe the selected consumer/router scope.
pub(crate) fn launch_subnet_with_ordinary_consent(
    role: crate::subnet_helper::spec::Role,
) -> io::Result<HelperChild> {
    launch_fixed_role(crate::subnet_helper::role::argument(role))
}
fn launch_fixed_role(argument: &'static str) -> io::Result<HelperChild> {
    verify_consent_executables(verify_installed_executable)?;
    let (frontend, helper) = UnixStream::pair()?;
    frontend.set_nonblocking(true)?;
    let stdin_fd: OwnedFd = helper.try_clone()?.into();
    let stdout_fd: OwnedFd = helper.into();
    let process = Command::new(PKEXEC_PATH)
        .arg("--disable-internal-agent")
        .arg(HELPER_PATH)
        .arg(argument)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::from(stdin_fd))
        .stdout(Stdio::from(stdout_fd))
        .stderr(Stdio::null())
        .spawn()?;
    // A failure to read identity does not discard the successfully spawned child or invent its exit.
    let birth = process_birth(process.id()).ok().flatten();
    Ok(HelperChild {
        process,
        packets: Some(frontend),
        birth,
        protocol_started: false,
    })
}

fn verify_consent_executables(mut verify: impl FnMut(&Path) -> io::Result<()>) -> io::Result<()> {
    for (path, component, missing) in [
        (
            PKEXEC_PATH,
            "System authorization tool",
            "Ask your system administrator to install polkit.",
        ),
        (
            HELPER_PATH,
            "Centeral VPN helper",
            "Ask your system administrator to install the Centeral VPN helper component.",
        ),
    ] {
        if let Err(error) = verify(Path::new(path)) {
            let kind = error.kind();
            let message = if kind == io::ErrorKind::NotFound {
                format!("{component} is missing at {path}. {missing}")
            } else {
                format!(
                    "{component} at {path} could not be verified. Ask your system administrator to check the installation. {error}"
                )
            };
            return Err(io::Error::new(kind, message));
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn fixed_consent_preflight_identifies_missing_or_untrusted_components() {
    use io::ErrorKind::{NotFound, PermissionDenied};

    for (target, kind, expected, visits) in [
        (
            PKEXEC_PATH,
            NotFound,
            "System authorization tool is missing at /usr/bin/pkexec. Ask your system administrator to install polkit.",
            vec![PKEXEC_PATH],
        ),
        (
            HELPER_PATH,
            NotFound,
            "Centeral VPN helper is missing at /usr/libexec/centeral-vpn-helper. Ask your system administrator to install the Centeral VPN helper component.",
            vec![PKEXEC_PATH, HELPER_PATH],
        ),
        (
            HELPER_PATH,
            PermissionDenied,
            "Centeral VPN helper at /usr/libexec/centeral-vpn-helper could not be verified. Ask your system administrator to check the installation. Owned fixture trust error",
            vec![PKEXEC_PATH, HELPER_PATH],
        ),
    ] {
        let mut checked = Vec::new();
        let error = verify_consent_executables(|path| {
            checked.push(path.to_path_buf());
            if path == Path::new(target) {
                Err(io::Error::new(kind, "Owned fixture trust error"))
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert_eq!(error.kind(), kind);
        assert_eq!(error.to_string(), expected);
        assert_eq!(
            checked,
            visits
                .into_iter()
                .map(std::path::PathBuf::from)
                .collect::<Vec<_>>()
        );
    }
}

fn process_birth(pid: u32) -> io::Result<Option<u64>> {
    let text = match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let (_, fields) = text
        .rsplit_once(')')
        .ok_or_else(|| io::Error::other("Invalid process identity"))?;
    let start = fields
        .split_whitespace()
        .nth(19)
        .ok_or_else(|| io::Error::other("Missing process birth"))?;
    Ok(Some(
        start
            .parse()
            .map_err(|_| io::Error::other("Invalid process birth"))?,
    ))
}

fn verify_installed_executable(path: &Path) -> io::Result<()> {
    for current in path.ancestors() {
        let metadata = fs::symlink_metadata(current)?;
        if metadata.uid() != 0
            || metadata.permissions().mode() & 0o022 != 0
            || metadata.file_type().is_symlink()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "VPN helper installation is not trusted",
            ));
        }
        if current == path {
            if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "VPN helper is not an installed executable",
                ));
            }
        } else if !metadata.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "VPN helper installation has an invalid parent",
            ));
        }
    }
    Ok(())
}
