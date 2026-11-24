//! Private unprivileged client-role launcher. Invocation requires ordinary installed polkit consent.
#![forbid(unsafe_code)]

use crate::client_helper_dispatcher::{ClientAccess, ClientBootstrap};
use crate::client_helper_protocol::ControlSender;
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::Duration;
use tokio::time::Instant;

const HELPER: &str = "/usr/libexec/centeral-vpn-helper";
const PKEXEC: &str = "/usr/bin/pkexec";

#[must_use = "retain actual Child and private socket until joined; an elapsed deadline is not cleanup"]
pub struct ClientHelperChild {
    child: Child,
    channel: Option<UnixStream>,
    packet_channel: Option<UnixStream>,
    helper_packet_channel: Option<OwnedFd>,
    bootstrap: Option<ControlSender>,
    bootstrap_started: bool,
    bootstrap_complete: bool,
    lifetime_byte: Option<u8>,
    disable_sent: bool,
}
#[derive(Debug)]
pub enum ChildWait {
    Exited(ExitStatus),
    Pending { pid: u32 },
}
impl ClientHelperChild {
    pub fn process_id(&self) -> u32 {
        self.child.id()
    }
    pub fn bootstrap_complete(&self) -> bool {
        self.bootstrap_complete
    }
    /// Invoke only after BindUnderlayHelper acknowledged this actual retained Child PID. If that
    /// SDK reply is uncertain, query the same actor; do not relaunch or send another ticket.
    pub fn begin_bootstrap(&mut self, value: &ClientBootstrap) -> io::Result<()> {
        if self.bootstrap_started || self.channel.is_none() {
            return Err(invalid(
                "Original bootstrap already started or channel closed",
            ));
        }
        if !value.binding.is_valid()
            || value.provider_pid == 0
            || value.provider_uid != rustix::process::getuid().as_raw()
        {
            return Err(invalid("Provider binding is invalid for the caller"));
        }
        self.bootstrap_started = true;
        let descriptor = self
            .helper_packet_channel
            .take()
            .ok_or_else(|| invalid("Original packet endpoint is absent"))?;
        let sender = ControlSender::bootstrap(value, descriptor)?;
        self.bootstrap = Some(sender);
        Ok(())
    }
    pub fn take_packet_transport(&mut self) -> io::Result<UnixStream> {
        if !self.bootstrap_complete {
            return Err(invalid("Wait for the original bootstrap delivery"));
        }
        self.packet_channel
            .take()
            .ok_or_else(|| invalid("Packet endpoint already handed out"))
    }
    pub fn try_progress(&mut self) -> io::Result<()> {
        let socket = self
            .channel
            .as_ref()
            .ok_or_else(|| invalid("Original helper channel is closed"))?;
        if let Some(sender) = self.bootstrap.as_mut() {
            match sender.try_progress(socket) {
                Ok(true) => {
                    self.bootstrap.take();
                    self.bootstrap_complete = true;
                }
                Ok(false) => return Ok(()),
                Err(error) if transient(&error) => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        if let Some(byte) = self.lifetime_byte {
            match rustix::net::send(
                socket,
                &[byte],
                rustix::net::SendFlags::DONTWAIT | rustix::net::SendFlags::NOSIGNAL,
            ) {
                Ok(1) => {
                    self.lifetime_byte = None;
                    self.disable_sent |= byte == 1;
                }
                Ok(_) => return Err(io::ErrorKind::WriteZero.into()),
                Err(error)
                    if error == rustix::io::Errno::AGAIN || error == rustix::io::Errno::INTR => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
    /// Schedule periodically while the original controller remains active. Backpressure retains one
    /// pending byte; do not let an unrelated task write another heartbeat to the same stream.
    pub fn heartbeat(&mut self) -> io::Result<()> {
        if !self.bootstrap_complete || self.disable_sent || self.lifetime_byte == Some(1) {
            return Err(invalid("Helper heartbeat is not active"));
        }
        self.lifetime_byte = Some(0);
        self.try_progress()
    }
    pub fn request_disable(&mut self) -> io::Result<()> {
        if self.disable_sent {
            return Ok(());
        }
        if !self.bootstrap_complete {
            return Err(invalid(
                "Before bootstrap, close the consent channel and join",
            ));
        }
        self.lifetime_byte = Some(1);
        self.try_progress()
    }
    pub fn disable_was_sent(&self) -> bool {
        self.disable_sent
    }
    /// Ordinary EOF only: no process/group signal or cross-UID /proc probe. A pending polkit dialog
    /// can outlive this socket; its original Child remains owned until actual exit is observed.
    pub fn close_channel(&mut self) {
        if let Some(channel) = self.channel.take() {
            let _ = channel.shutdown(std::net::Shutdown::Both);
        }
    }
    pub async fn wait_until(&mut self, deadline: Instant) -> io::Result<ChildWait> {
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(ChildWait::Exited(status));
            }
            if Instant::now() >= deadline {
                return Ok(ChildWait::Pending {
                    pid: self.child.id(),
                });
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// This only launches the fixed installed helper in a fixed client role. It does not send a ticket,
/// establish underlay coverage or activate routing. The GUI and Provider stay unprivileged.
pub fn launch_with_consent(access: ClientAccess) -> io::Result<ClientHelperChild> {
    if rustix::process::getuid().as_raw() == 0
        || rustix::process::getuid() != rustix::process::geteuid()
    {
        return Err(invalid("The frontend must run as its ordinary user"));
    }
    verify_install(Path::new(PKEXEC))?;
    verify_install(Path::new(HELPER))?;
    let (frontend, helper) = UnixStream::pair()?;
    let (packet_channel, helper_packet_channel) = UnixStream::pair()?;
    packet_channel.set_nonblocking(true)?;
    helper_packet_channel.set_nonblocking(true)?;
    frontend.set_nonblocking(true)?;
    let input: OwnedFd = helper.try_clone()?.into();
    let output: OwnedFd = helper.into();
    let child = Command::new(PKEXEC)
        .arg("--disable-internal-agent")
        .arg(HELPER)
        .arg(access.argument())
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::from(input))
        .stdout(Stdio::from(output))
        .stderr(Stdio::null())
        .spawn()?;
    Ok(ClientHelperChild {
        child,
        channel: Some(frontend),
        packet_channel: Some(packet_channel),
        helper_packet_channel: Some(helper_packet_channel.into()),
        bootstrap: None,
        bootstrap_started: false,
        bootstrap_complete: false,
        lifetime_byte: None,
        disable_sent: false,
    })
}
fn verify_install(path: &Path) -> io::Result<()> {
    for component in path.ancestors() {
        let metadata = fs::symlink_metadata(component)?;
        if metadata.uid() != 0
            || metadata.permissions().mode() & 0o022 != 0
            || metadata.file_type().is_symlink()
            || (component == path
                && (!metadata.is_file() || metadata.permissions().mode() & 0o111 == 0))
            || (component != path && !metadata.is_dir())
        {
            return Err(invalid("Helper installation is not root-owned and fixed"));
        }
    }
    Ok(())
}
fn transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
