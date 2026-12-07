//! Linux-only safe inherited socket adapter. Staged against locked rustix 1.1.4 APIs.
#![forbid(unsafe_code)]

use crate::protocol::{Access, InvokingUser};
use rustix::net::{AddressFamily, SocketType, sockopt};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;

pub struct InheritedSocket {
    pub user: InvokingUser,
    pub mode: Access,
    pub stream: tokio::net::UnixStream,
}

pub fn take_inherited_socket() -> io::Result<InheritedSocket> {
    let arguments: Vec<_> = std::env::args_os().take(4).collect();
    if arguments.len() != 2 {
        return Err(invalid());
    }
    let mode =
        Access::from_argument(arguments[1].to_str().ok_or_else(invalid)?).map_err(|_| invalid())?;
    let (user, stream) = take_verified_socket()?;
    Ok(InheritedSocket { user, mode, stream })
}

pub fn take_recovery_socket() -> io::Result<(InvokingUser, tokio::net::UnixStream)> {
    let arguments: Vec<_> = std::env::args_os().take(4).collect();
    if arguments.len() != 2
        || arguments[1].to_str() != Some(crate::host_recovery_protocol::ARGUMENT)
    {
        return Err(invalid());
    }
    take_verified_socket()
}
pub(crate) struct MeshInheritedSocket {
    pub(crate) user: InvokingUser,
    pub(crate) provider_pid: u32,
    pub(crate) stream: tokio::net::UnixStream,
}
pub(crate) fn take_mesh_socket() -> io::Result<MeshInheritedSocket> {
    let arguments: Vec<_> = std::env::args_os().take(4).collect();
    if arguments.len() != 2 || arguments[1].to_str() != Some(crate::mesh_helper::ARGUMENT) {
        return Err(invalid());
    }
    // Reuse exact root/UID/inherited-socket/host-namespace checks, with no alternate path.
    let (user, stream) = take_verified_socket()?;
    let peer = sockopt::socket_peercred(&stream)?;
    let provider_pid = u32::try_from(peer.pid.as_raw_nonzero().get()).map_err(|_| invalid())?;
    if provider_pid == 0 || peer.uid.as_raw() != user.uid() {
        return Err(invalid());
    }
    Ok(MeshInheritedSocket {
        user,
        provider_pid,
        stream,
    })
}
pub(crate) struct SubnetInheritedSocket {
    pub(crate) user: InvokingUser,
    pub(crate) provider_pid: u32,
    pub(crate) role: crate::subnet_helper::spec::Role,
    pub(crate) stream: tokio::net::UnixStream,
}
pub(crate) fn take_subnet_socket() -> io::Result<SubnetInheritedSocket> {
    let arguments: Vec<_> = std::env::args_os().take(4).collect();
    if arguments.len() != 2 {
        return Err(invalid());
    }
    let role =
        crate::subnet_helper::role::parse_argument(arguments[1].to_str().ok_or_else(invalid)?)?;
    let (user, stream) = take_verified_socket()?;
    let peer = sockopt::socket_peercred(&stream)?;
    let provider_pid = u32::try_from(peer.pid.as_raw_nonzero().get()).map_err(|_| invalid())?;
    if provider_pid == 0 || peer.uid.as_raw() != user.uid() {
        return Err(invalid());
    }
    Ok(SubnetInheritedSocket {
        user,
        provider_pid,
        role,
        stream,
    })
}
fn take_verified_socket() -> io::Result<(InvokingUser, tokio::net::UnixStream)> {
    let uid_text = std::env::var("PKEXEC_UID").map_err(|_| invalid())?;
    if uid_text.is_empty()
        || uid_text.len() > 10
        || !uid_text.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(invalid());
    }
    let pkexec_uid = uid_text.parse::<u32>().map_err(|_| invalid())?;
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    if sockopt::socket_type(&stdin)? != SocketType::STREAM
        || sockopt::socket_domain(&stdin)? != AddressFamily::UNIX
        || sockopt::socket_type(&stdout)? != SocketType::STREAM
        || sockopt::socket_domain(&stdout)? != AddressFamily::UNIX
    {
        return Err(invalid());
    }
    let input_stat = rustix::fs::fstat(&stdin)?;
    let output_stat = rustix::fs::fstat(&stdout)?;
    let peer = sockopt::socket_peercred(&stdin)?;
    let user = InvokingUser::verified(
        rustix::process::getuid().as_raw(),
        rustix::process::geteuid().as_raw(),
        pkexec_uid,
        peer.uid.as_raw(),
        input_stat.st_dev == output_stat.st_dev && input_stat.st_ino == output_stat.st_ino,
    )
    .map_err(|_| invalid())?;
    // Read identity only. Never enter/create a namespace or replace an unavailable access path.
    let own_namespace = std::fs::metadata("/proc/self/ns/net")?;
    let host_namespace = std::fs::metadata("/proc/1/ns/net")?;
    if own_namespace.dev() != host_namespace.dev() || own_namespace.ino() != host_namespace.ino() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "VPN helper requires its installed host namespace",
        ));
    }
    // Safe owned duplication, after type/identity validation; no from_raw_fd or unsafe boundary.
    let socket = UnixStream::from(rustix::io::fcntl_dupfd_cloexec(&stdin, 3)?);
    socket.set_nonblocking(true)?;
    let stream = tokio::net::UnixStream::from_std(socket)?;
    Ok((user, stream))
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Invalid VPN helper invocation",
    )
}
