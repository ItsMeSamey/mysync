//! Linux local ordinary app identity foundation. No app-id string, pid,
//! executable path or signer claim is accepted from the request. This
//! authenticates the actual connected executable, not arbitrary scripts
//! running under a shared interpreter or a malicious same-UID account
//! owner. The common provider actor must retain this exact lease on its FD.
use nix::sys::socket::{
    getsockopt,
    sockopt::{PeerCredentials, PeerPidfd},
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{ffi::OsStrExt, fs::MetadataExt, net::UnixStream},
    },
    path::{Path, PathBuf},
};

const MAX_EXECUTABLE_HASH: u64 = 512 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    inode: u64,
    uid: u32,
    mode: u32,
    len: u64,
    mtime: i64,
    mtime_ns: i64,
    ctime: i64,
    ctime_ns: i64,
}
impl From<&Metadata> for FileStamp {
    fn from(m: &Metadata) -> Self {
        Self {
            dev: m.dev(),
            inode: m.ino(),
            uid: m.uid(),
            mode: m.mode(),
            len: m.len(),
            mtime: m.mtime(),
            mtime_ns: m.mtime_nsec(),
            ctime: m.ctime(),
            ctime_ns: m.ctime_nsec(),
        }
    }
}

/// Stable namespace digest and actual installation ownership binding. Never
/// expose the local executable path or pid in the local wire reply. For
/// dedicated root-owned, immutable installation paths the OS root owner is
/// update authority. User-owned copies require the exact executable content;
/// a content change refuses original data rather than silently adopting it.
/// Cross-platform aliases need an independently verified publisher identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DesktopOwnIdentity {
    pub(super) namespace: String,
    pub(super) binding: String,
    pub(super) label: String,
    pub(super) known_wikidict: bool,
    known_mykb: bool,
}

pub(super) struct DesktopPeerLease {
    peer_pid: i32,
    uid: u32,
    pidfd: OwnedFd,
    executable: File,
    canonical: PathBuf,
    stamp: FileStamp,
    identity: DesktopOwnIdentity,
}

fn unavailable() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Application executable identity unavailable",
    )
}
fn retired() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Original application executable retired",
    )
}
fn proc_executable(pid: i32) -> PathBuf {
    PathBuf::from(format!("/proc/{pid}/exe"))
}

/// SO_PEERPIDFD binds the kernel's original connection process, not a
/// later pidfd_open of a recycled numeric SO_PEERCRED PID.
fn live_pidfd(pidfd: &OwnedFd, pid: i32) -> io::Result<()> {
    let mut watched = [PollFd::new(pidfd, PollFlags::IN)];
    if poll(
        &mut watched,
        Some(&Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        }),
    )
    .map_err(|_| retired())?
        != 0
    {
        return Err(retired());
    }
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd()))
        .map_err(|_| retired())?;
    let observed = info
        .lines()
        .filter_map(|line| line.strip_prefix("Pid:"))
        .map(str::trim)
        .collect::<Vec<_>>();
    if observed.len() != 1 || observed[0].parse::<i32>().ok() != Some(pid) {
        return Err(retired());
    }
    Ok(())
}
fn stable_path_owner(path: &Path, uid: u32, root_install: bool) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(unavailable());
    }
    for component in path.ancestors().skip(1) {
        let meta = fs::symlink_metadata(component).map_err(|_| unavailable())?;
        if !meta.is_dir()
            || meta.mode() & 0o022 != 0
            || (root_install && meta.uid() != 0)
            || (!root_install && !matches!(meta.uid(), 0) && meta.uid() != uid)
        {
            return Err(unavailable());
        }
    }
    Ok(())
}
fn executable_stamp(file: &File, uid: u32) -> io::Result<FileStamp> {
    let meta = file.metadata().map_err(|_| unavailable())?;
    if !meta.is_file()
        || meta.mode() & 0o111 == 0
        || meta.mode() & 0o6022 != 0
        || (meta.uid() != 0 && meta.uid() != uid)
    {
        return Err(unavailable());
    }
    Ok(FileStamp::from(&meta))
}
fn inspect_executable(pid: i32, uid: u32) -> io::Result<(File, PathBuf, FileStamp)> {
    let proc = proc_executable(pid);
    let file = File::open(&proc).map_err(|_| unavailable())?;
    let stamp = executable_stamp(&file, uid)?;
    let path = fs::read_link(&proc).map_err(|_| unavailable())?;
    // A deleted/replaced binary or a different mount namespace mapping
    // must never be mistaken for a new file at the same textual path.
    let canonical = fs::canonicalize(&path).map_err(|_| unavailable())?;
    if path != canonical {
        return Err(unavailable());
    }
    stable_path_owner(&canonical, uid, stamp.uid == 0)?;
    let installed = fs::symlink_metadata(&canonical).map_err(|_| unavailable())?;
    if !installed.is_file() || FileStamp::from(&installed) != stamp {
        return Err(unavailable());
    }
    let proc_again = File::open(&proc).map_err(|_| unavailable())?;
    if executable_stamp(&proc_again, uid)? != stamp {
        return Err(unavailable());
    }
    Ok((file, canonical, stamp))
}
fn identity(path: &Path, file: &File, stamp: FileStamp) -> io::Result<DesktopOwnIdentity> {
    let path_bytes = path.as_os_str().as_bytes();
    if path_bytes.len() > 4096 {
        return Err(unavailable());
    }
    let mut namespace = Sha256::new();
    namespace.update(b"MySync Linux executable namespace v1\0");
    namespace.update((path_bytes.len() as u32).to_be_bytes());
    namespace.update(path_bytes);
    let namespace = hex::encode(namespace.finalize());
    let label = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty() && name.len() <= 128 && !name.chars().any(char::is_control))
        .ok_or_else(unavailable)?;
    // Explicitly do not attribute arbitrary scripts to their interpreter.
    // Dedicated app binary identity is the supported principal; shared
    // application hosts need an OS sandbox/publisher capability separately.
    if matches!(
        label,
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "busybox"
            | "env"
            | "python"
            | "python3"
            | "node"
            | "java"
            | "ruby"
            | "perl"
            | "mysync"
            | "centeral-provider"
            | "centeral-account"
            | "centeral-passwords"
            | "centeral-folders"
            | "mypass"
    ) || (label == "mykb" && !(stamp.uid == 0 && path == Path::new("/usr/bin/mykb"))) {
        return Err(unavailable());
    }
    let mut binding = Sha256::new();
    binding.update(b"MySync Linux executable ownership binding v1\0");
    binding.update(namespace.as_bytes());
    if stamp.uid == 0 {
        binding.update(b"root-installed-path");
    } else {
        // User-owned binaries lack a privileged package update provenance.
        // Revalidate content once on admission, never reread it per chunk.
        if stamp.len > MAX_EXECUTABLE_HASH {
            return Err(unavailable());
        }
        binding.update(b"unprivileged-content");
        let mut read = file.try_clone().map_err(|_| unavailable())?;
        let mut buffer = [0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let got = read.read(&mut buffer).map_err(|_| unavailable())?;
            if got == 0 {
                break;
            }
            total = total.checked_add(got as u64).ok_or_else(unavailable)?;
            if total > stamp.len {
                return Err(unavailable());
            }
            binding.update(&buffer[..got]);
        }
        if total != stamp.len || FileStamp::from(&file.metadata()?) != stamp {
            return Err(unavailable());
        }
    }
    Ok(DesktopOwnIdentity {
        namespace: format!("owned-app-v1:{namespace}"),
        binding: hex::encode(binding.finalize()),
        label: label.to_owned(),
        known_wikidict: stamp.uid == 0 && path == Path::new("/usr/bin/wikidict-gui"),
        known_mykb: stamp.uid == 0 && path == Path::new("/usr/bin/mykb"),
    })
}

impl DesktopPeerLease {
    pub(super) fn capture(stream: &UnixStream) -> io::Result<Self> {
        let cred = getsockopt(stream, PeerCredentials).map_err(|_| unavailable())?;
        let pid = cred.pid();
        let uid = cred.uid();
        if pid <= 0 || uid != rustix::process::geteuid().as_raw() {
            return Err(unavailable());
        }
        let pidfd = getsockopt(stream, PeerPidfd).map_err(|_| unavailable())?;
        live_pidfd(&pidfd, pid)?;
        let (executable, canonical, stamp) = inspect_executable(pid, uid)?;
        let identity = identity(&canonical, &executable, stamp)?;
        let lease = Self {
            peer_pid: pid,
            uid,
            pidfd,
            executable,
            canonical,
            stamp,
            identity,
        };
        lease.check_current()?;
        Ok(lease)
    }
    pub(super) fn identity(&self) -> &DesktopOwnIdentity {
        &self.identity
    }
    /// Same original pidfd and executable incarnation; new exec, death,
    /// path replacement or changed owner cannot inherit an open dialogue.
    pub(super) fn check_current(&self) -> io::Result<()> {
        live_pidfd(&self.pidfd, self.peer_pid)?;
        if executable_stamp(&self.executable, self.uid)? != self.stamp {
            return Err(retired());
        }
        let (_, path, stamp) = inspect_executable(self.peer_pid, self.uid)?;
        if path != self.canonical || stamp != self.stamp {
            return Err(retired());
        }
        live_pidfd(&self.pidfd, self.peer_pid)?;
        Ok(())
    }
}

/// The Provider's ordinary local FD handler. Only the actual accepted
/// kernel-bound socket can construct this peer lease, no caller identity DTO.
pub(super) fn serve_connection(
    service:super::CenteralService,
    connection:centeral_sdk::OwnedResourceConnection,
    runtime:&tokio::runtime::Handle,
)->Result<(),&'static str>{
    struct DesktopSocket{connection:centeral_sdk::OwnedResourceConnection,peer:DesktopPeerLease}
    impl std::io::Read for DesktopSocket{
        fn read(&mut self,b:&mut[u8])->io::Result<usize>{self.connection.read(b)}
    }
    impl std::io::Write for DesktopSocket{
        fn write(&mut self,b:&[u8])->io::Result<usize>{self.connection.write(b)}
        fn flush(&mut self)->io::Result<()>{self.connection.flush()}
    }
    impl super::local_integration::PasswordsTransport for DesktopSocket{
        fn check_live(&mut self)->io::Result<()>{self.connection.check_live()?;self.peer.check_current()}
    }
    let peer=DesktopPeerLease::capture(connection.socket()).map_err(|_|"Application executable identity unavailable")?;
    if peer.identity.known_mykb {
        let mut socket=DesktopSocket{connection,peer};
        return runtime.block_on(super::desktop_keyboard_offer::serve(service,&mut socket))
            .map_err(|_|"Original keyboard offer unavailable");
    }
    let exchange=runtime.block_on(super::local_integration::own_data::open_desktop(service,peer.identity()))
        .map_err(|_|"Original application data owner unavailable")?;
    let mut socket=DesktopSocket{connection,peer};
    runtime.block_on(exchange.serve(&mut socket)).map_err(|_|"Resource exchange unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{process::Command, time::Duration};
    #[test]
    fn real_connected_pidfd_owns_exact_executable_not_claimed_text() {
        let (client, server) = UnixStream::pair().unwrap();
        let lease =
            DesktopPeerLease::capture(&server).expect("actual current test executable identity");
        assert!(lease.identity().namespace.starts_with("owned-app-v1:"));
        assert_eq!(lease.identity().binding.len(), 64);
        assert!(lease.check_current().is_ok());
        drop(client);
        // PID itself still alive; transport EOF retires the actor separately.
    }
    // This exact child connects to its parent's owned temporary test socket.
    // No app/path is asserted in the message as a credential.
    #[test]
    #[ignore = "owned subprocess fixture entry only"]
    fn desktop_peer_child() {
        if let Ok(path) = std::env::var("MYSYNC_PEER_TEST_SOCKET") {
            let mut stream = UnixStream::connect(path).unwrap();
            use std::io::Write;
            stream.write_all(b"owned").unwrap();
            let mut stop = [0];
            stream.read_exact(&mut stop).unwrap();
        }
    }
    #[test]
    fn original_child_pidfd_refuses_after_actual_process_exit() {
        use std::io::Write;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("owned.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "service::desktop_own_data_identity::tests::desktop_peer_child",
            ])
            .env("MYSYNC_PEER_TEST_SOCKET", &path)
            .spawn()
            .unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut marker = [0; 5];
        stream.read_exact(&mut marker).unwrap();
        assert_eq!(&marker, b"owned");
        let lease = DesktopPeerLease::capture(&stream).unwrap();
        assert_eq!(lease.peer_pid as u32, child.id());
        stream.write_all(&[0]).unwrap();
        assert!(child.wait().unwrap().success());
        assert!(lease.check_current().is_err());
    }
}
