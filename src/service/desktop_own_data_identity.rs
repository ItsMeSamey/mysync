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
use super::desktop_resource_retirement::{RetirementMonitor,retired};
use std::time::Instant;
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
    #[cfg(feature = "gallery-owner-review")]
    gid: u32,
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
            #[cfg(feature = "gallery-owner-review")]
            gid: m.gid(),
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
    pub(super) known_mydl: bool,
    pub(super) known_mycal: bool,
    #[cfg(feature = "gallery-owner-review")]
    pub(super) gallery: Option<super::gallery_owner::Candidate>,
    known_mykb: bool,
    known_myfm: bool,
    pub(super) known_control:bool,
    pub(super) known_mymail:bool,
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
fn historical_wikidict_path(path: &Path, uid: u32) -> bool {
    uid == 0 && path == Path::new("/usr/bin/wikidict")
}

fn mycal_path(path: &Path, uid: u32) -> bool {
    uid == 0 && path == Path::new("/usr/bin/MyCal")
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
    #[cfg(feature = "gallery-owner-review")]
    let gallery = if path.as_os_str() == super::gallery_owner::EXECUTABLE {
        use std::os::unix::fs::FileExt;
        let mut magic = [0; 4];
        file.read_exact_at(&mut magic, 0).map_err(|_| unavailable())?;
        Some(super::gallery_owner::linux(path, stamp.uid, stamp.gid, stamp.mode, magic)
            .ok_or_else(unavailable)?)
    } else {
        None
    };
    Ok(DesktopOwnIdentity {
        #[cfg(feature = "gallery-owner-review")]
        gallery,
        namespace: format!("owned-app-v1:{namespace}"),
        binding: hex::encode(binding.finalize()),
        label: label.to_owned(),
        known_wikidict: historical_wikidict_path(path, stamp.uid),
        known_mydl: stamp.uid == 0 && path.as_os_str() == "/usr/bin/mydl-desktop",
        known_mycal: mycal_path(path, stamp.uid),
        known_mykb: stamp.uid == 0 && path == Path::new("/usr/bin/mykb"),
        known_myfm: stamp.uid == 0 && path == Path::new("/usr/bin/myfm"),
        known_control:stamp.uid==0&&path==Path::new("/usr/bin/control"),
        known_mymail:stamp.uid==0&&path==Path::new("/usr/bin/mymail"),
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

pub(super) struct DesktopSocket{
    connection:centeral_sdk::OwnedResourceConnection,
    peer:DesktopPeerLease,
    monitor:Option<RetirementMonitor>,
    role:Option<u8>,
}
impl DesktopSocket{
    fn new(connection:centeral_sdk::OwnedResourceConnection,peer:DesktopPeerLease)->Self{
        Self{connection,peer,monitor:None,role:None}
    }
    /// Called by the single trusted dispatcher AFTER exact OS identity,
    /// account and mode confirmation. The role can never switch on this FD.
    pub(super) fn configure_role(&mut self,mode:u8)->io::Result<()>{
        use centeral_sdk::RetainedResourceRole::*;
        if self.role.is_some(){return Err(retired());}
        self.connection.check_live()?;self.peer.check_current()?;
        let retained=match mode {5=>Some(ControlPortable),9=>Some(FolderHost),10=>Some(ReviewedBrowse),6|7|8=>None,_=>return Err(unavailable())};
        let monitor=RetirementMonitor::new(self.connection.socket(),&self.peer.pidfd,retained.is_some())?;
        if let Some(role)=retained{self.connection.begin_retained(role)?;}
        self.monitor=Some(monitor);self.role=Some(mode);
        self.check_original()
    }
    pub(super) fn begin_retained(&self)->io::Result<()>{
        // The verified dispatcher already upgraded exactly once; this
        // assertion never changes the frame timer or original role.
        if self.connection.is_retained(){self.check_original()}else{Err(retired())}
    }
    pub(super) fn set_frame_deadline(&mut self,deadline:Option<Instant>)->io::Result<()>{
        self.check_original()?;self.connection.set_frame_deadline(deadline)
    }
    pub(super) fn retirement_signal(&self)->io::Result<impl std::future::Future<Output=io::Result<()>>+'_>{
        self.check_original()?;
        Ok(self.monitor.as_ref().ok_or_else(unavailable)?.wait())
    }
    /// Only the verified Control mode-7 dispatcher may call after its
    /// original reviewed-offer admission, before any actor reservation.
    #[cfg(feature="desktop-native-control-file")]
    pub(super) fn recv_control_source_fd(&mut self,expected_size:u64)->io::Result<File>{
        if self.role!=Some(centeral_sdk::resource_exchange::CONTROL_FILE_ACTOR)||!self.peer.identity.known_control{return Err(unavailable());}
        self.check_original()?;
        let file=loop{
            self.wait_fd(PollFlags::IN)?;
            match super::desktop_resource_fd::receive_one(self.connection.socket(),expected_size){
                Err(error) if error.kind()==io::ErrorKind::WouldBlock||error.kind()==io::ErrorKind::Interrupted=>continue,
                result=>break result?,
            }
        };
        super::desktop_resource_fd::require_eof(self)?;
        self.check_original()?;
        Ok(file)
    }
    #[cfg(feature="desktop-native-control-file")]
    pub(super) fn retain_original_peer(&self)->io::Result<DesktopPeerLease>{
        self.check_original()?;
        let peer=&self.peer;
        let copy=DesktopPeerLease{peer_pid:peer.peer_pid,uid:peer.uid,pidfd:peer.pidfd.try_clone()?,
            executable:peer.executable.try_clone()?,canonical:peer.canonical.clone(),stamp:peer.stamp,identity:peer.identity.clone()};
        copy.check_current()?;
        Ok(copy)
    }
    #[cfg(feature="desktop-native-control-file")]
    pub(super) fn same_original_peer(&self,old:&DesktopPeerLease)->bool{
        self.peer.peer_pid==old.peer_pid&&self.peer.uid==old.uid&&self.peer.stamp==old.stamp
            &&self.peer.canonical==old.canonical&&old.check_current().is_ok()&&self.check_original().is_ok()
    }
    pub(super) fn endpoint_marker(&self)->&str{self.connection.endpoint_marker()}
    pub(super) fn retain_endpoint(&self)->centeral_sdk::EndpointRetention{self.connection.retain_endpoint()}
    fn check_original(&self)->io::Result<()>{
        self.connection.check_live()?;
        if let Some(monitor)=self.monitor.as_ref(){monitor.check_live()?;}
        self.peer.check_current()?;
        self.connection.check_live()?;
        if let Some(monitor)=self.monitor.as_ref(){monitor.check_live()?;}
        Ok(())
    }
    fn wait_fd(&self,interest:PollFlags)->io::Result<()>{
        if self.monitor.is_none(){return Ok(());}
        let socket=self.connection.socket();
        let mut events=interest|PollFlags::HUP|PollFlags::ERR;
        if self.connection.is_retained(){events|=PollFlags::RDHUP;}
        loop{
            let timeout=self.connection.io_deadline()?.map(|at|{
                let duration=at.saturating_duration_since(Instant::now());
                Timespec{tv_sec:i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),tv_nsec:i64::from(duration.subsec_nanos())}
            });
            let mut watched=[PollFd::new(&self.peer.pidfd,PollFlags::IN),PollFd::new(socket,events)];
            match poll(&mut watched,timeout.as_ref()){
                Err(rustix::io::Errno::INTR)=>continue,
                Err(error)=>return Err(error.into()),
                Ok(0)=>return Err(io::Error::new(io::ErrorKind::TimedOut,"Original resource frame timed out")),
                Ok(_)=>{}
            }
            if !watched[0].revents().is_empty(){return Err(retired());}
            let ready=watched[1].revents();
            if ready.intersects(PollFlags::HUP|PollFlags::ERR|PollFlags::NVAL)
                || (self.connection.is_retained()&&ready.contains(PollFlags::RDHUP)){return Err(retired());}
            if ready.intersects(interest){self.connection.check_live()?;return Ok(());}
            return Err(retired());
        }
    }
}
impl Read for DesktopSocket{
    fn read(&mut self,b:&mut[u8])->io::Result<usize>{
        if !b.is_empty(){self.wait_fd(PollFlags::IN)?;}
        self.connection.read(b)
    }
}
impl Write for DesktopSocket{
    fn write(&mut self,b:&[u8])->io::Result<usize>{
        if !b.is_empty(){
            if self.monitor.is_some(){self.connection.start_frame()?;}
            self.wait_fd(PollFlags::OUT)?;
        }
        self.connection.write(b)
    }
    fn flush(&mut self)->io::Result<()>{self.connection.flush()}
}
impl super::local_integration::PasswordsTransport for DesktopSocket{
    fn check_live(&mut self)->io::Result<()>{self.check_original()}
}

#[cfg(feature="desktop-native-folder")]
impl super::desktop_folder_rw::FolderTransport for DesktopSocket{
    fn begin_retained(&mut self)->io::Result<()>{DesktopSocket::begin_retained(self)}
    fn set_frame_deadline(&mut self,deadline:Option<Instant>)->io::Result<()>{DesktopSocket::set_frame_deadline(self,deadline)}
    fn retirement_signal(&self)->io::Result<impl std::future::Future<Output=io::Result<()>>+'_>{DesktopSocket::retirement_signal(self)}
}

#[cfg(feature="desktop-native-control")]
impl super::local_integration::own_data::ControlRetainedTransport for DesktopSocket{
    fn start_control_frame(&mut self)->io::Result<()>{self.set_frame_deadline(Some(Instant::now()+std::time::Duration::from_secs(40)))}
    fn finish_control_frame(&mut self)->io::Result<()>{self.set_frame_deadline(None)}
    fn control_retirement_signal(&self)->io::Result<impl std::future::Future<Output=io::Result<()>>+'_>{DesktopSocket::retirement_signal(self)}
}

/// Shared specialized desktop identity; no ordinary resource or active
/// roster is read before selecting the authorized mode. The original
/// service instance and native session-write epoch are retained.
#[cfg(any(feature="desktop-native-folder",feature="desktop-native-control",feature="desktop-native-mail"))]
struct DesktopIdentitySnapshot{
    account:String,local:String,provider:std::sync::Arc<str>,write_generation:Option<String>,
}
#[cfg(any(feature="desktop-native-folder",feature="desktop-native-control",feature="desktop-native-mail"))]
impl DesktopIdentitySnapshot{
    fn exact_local(state:&super::ServiceState)->io::Result<(&str,&str)>{
        let account=state.local_public_key.as_str();let local=state.current_device_id.as_str();
        if ![account,local].iter().all(|id|id.len()==64&&id.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))){
            return Err(unavailable());
        }
        let mut current=state.devices.iter().filter(|row|row.current);
        if !current.next().is_some_and(|row|!row.revoked&&row.id==local)||current.next().is_some(){return Err(retired());}
        Ok((account,local))
    }
    async fn capture(service:&super::CenteralService)->io::Result<Self>{
        let state=service.state.lock().await;
        if service.local_integrations.admission_closed(){return Err(retired());}
        let (account,local)=Self::exact_local(&state)?;
        Ok(Self{account:account.into(),local:local.into(),provider:service.provider_write_generation.clone(),
            write_generation:state.session_write_generation.as_ref().and_then(|generation|generation.current_for(&service.provider_write_generation)).map(str::to_owned)})
    }
    async fn verify(&self,service:&super::CenteralService)->io::Result<()>{
        let state=service.state.lock().await;
        if service.local_integrations.admission_closed()
            ||!std::sync::Arc::ptr_eq(&self.provider,&service.provider_write_generation)
            ||Self::exact_local(&state)?!=(self.account.as_str(),self.local.as_str())
            ||state.session_write_generation.as_ref().and_then(|generation|generation.current_for(&service.provider_write_generation))!=self.write_generation.as_deref(){
            return Err(retired());
        }
        Ok(())
    }
}
#[cfg(any(feature="desktop-native-folder",feature="desktop-native-control",feature="desktop-native-mail"))]
async fn confirm_specialized(service:&super::CenteralService,socket:&mut DesktopSocket,allowed:&[u8])->Result<(DesktopIdentitySnapshot,u8),String>{
    use centeral_sdk::resource_exchange;
    let original=DesktopIdentitySnapshot::capture(service).await.map_err(|_|"Original provider identity unavailable")?;
    socket.check_original().map_err(|_|"Original application retired")?;
    resource_exchange::write_identity(socket,&original.account,&original.local)?;
    let mode=resource_exchange::read_confirmation_mode_checked(socket,allowed,&original.account,
        |socket|socket.check_original().map_err(|_|"Original application retired"))?;
    original.verify(service).await.map_err(|_|"Original provider identity changed")?;
    socket.check_original().map_err(|_|"Original application retired")?;
    Ok((original,mode))
}

/// The Provider's ordinary local FD handler. Only the actual accepted
/// kernel-bound socket can construct this peer lease, no caller identity DTO.
pub(super) fn serve_connection(
    service:super::CenteralService,
    connection:centeral_sdk::OwnedResourceConnection,
    runtime:&tokio::runtime::Handle,
)->Result<(),&'static str>{
    let peer=DesktopPeerLease::capture(connection.socket()).map_err(|_|"Application executable identity unavailable")?;
    if peer.identity.known_mykb {
        let mut socket=DesktopSocket::new(connection,peer);
        return runtime.block_on(super::desktop_keyboard_offer::serve(service,&mut socket))
            .map_err(|_|"Original keyboard offer unavailable");
    }
    #[cfg(feature="desktop-native-mail")]
    if peer.identity.known_mymail{
        use centeral_sdk::resource_exchange::{IDENTITY_ONLY,MAIL_OWNER};
        let mut socket=DesktopSocket::new(connection,peer);
        return runtime.block_on(async{
            let (original,mode)=confirm_specialized(&service,&mut socket,&[MAIL_OWNER]).await?;
            if mode==IDENTITY_ONLY{return Ok(());}
            let exchange=super::local_integration::own_data::open_mail_desktop(service.clone(),socket.peer.identity()).await?;
            if exchange.desktop_identity()!=(original.account.as_str(),original.local.as_str()){return Err("Original MyMail owner changed".into());}
            original.verify(&service).await.map_err(|_|"Original MyMail provider identity changed")?;
            exchange.serve_mail_confirmed(&mut socket).await
        }).map_err(|_|"Original typed MyMail exchange unavailable");
    }
    #[cfg(feature="desktop-native-control")]
    if peer.identity.known_control{
        use centeral_sdk::resource_exchange::{IDENTITY_ONLY,CONTROL_PORTABLE};
        let mut socket=DesktopSocket::new(connection,peer);
        return runtime.block_on(async{
            #[cfg(feature="desktop-native-control-file")]
            let allowed=&[CONTROL_PORTABLE,centeral_sdk::resource_exchange::CONTROL_FILE_METADATA,centeral_sdk::resource_exchange::CONTROL_FILE_ACTOR][..];
            #[cfg(not(feature="desktop-native-control-file"))]
            let allowed=&[CONTROL_PORTABLE][..];
            let (original,mode)=confirm_specialized(&service,&mut socket,allowed).await?;
            if mode==IDENTITY_ONLY{return Ok(());}
            #[cfg(feature="desktop-native-control-file")]
            if mode!=CONTROL_PORTABLE{
                socket.configure_role(mode).map_err(|_|"Original Control file role unavailable")?;
                original.verify(&service).await.map_err(|_|"Original Control file provider identity changed")?;
                return super::local_integration::control_file::serve(service,&mut socket,mode,&original.account,&original.local,original.write_generation).await;
            }
            let exchange=super::local_integration::own_data::open_control_desktop(service.clone(),socket.peer.identity()).await?;
            if exchange.desktop_identity()!=(original.account.as_str(),original.local.as_str()){return Err("Original Control owner changed".into());}
            original.verify(&service).await.map_err(|_|"Original Control provider identity changed")?;
            socket.configure_role(mode).map_err(|_|"Original Control role unavailable")?;
            original.verify(&service).await.map_err(|_|"Original Control provider identity changed")?;
            // Only this actual verified Linux desktop route may seed. Android
            // future adapter must independently bind existing replicated data.
            exchange.serve_control_confirmed(&mut socket,true).await
        }).map_err(|_|"Original typed Control exchange unavailable");
    }
    #[cfg(feature="desktop-native-folder")]
    if peer.identity.known_myfm {
        use centeral_sdk::resource_exchange::{IDENTITY_ONLY,ORDINARY_OWN_DATA,FOLDER_REQUEST,FOLDER_HOST,REVIEWED_FOLDER};
        let mut socket=DesktopSocket::new(connection,peer);
        return runtime.block_on(async {
            let (original,mode)=confirm_specialized(&service,&mut socket,&[ORDINARY_OWN_DATA,FOLDER_REQUEST,FOLDER_HOST,REVIEWED_FOLDER]).await?;
            if mode==IDENTITY_ONLY{return Ok(());}
            if mode==ORDINARY_OWN_DATA{
                let exchange=super::local_integration::own_data::open_desktop(service.clone(),socket.peer.identity()).await?;
                if exchange.desktop_identity()!=(original.account.as_str(),original.local.as_str()){return Err("Original ordinary owner changed".into());}
                original.verify(&service).await.map_err(|_|"Original provider identity changed")?;
                return exchange.serve_confirmed(&mut socket).await;
            }
            socket.configure_role(mode).map_err(|_|"Original folder role unavailable")?;
            original.verify(&service).await.map_err(|_|"Original provider identity changed")?;
            let hosts=service.desktop_folder_hosts.clone();
            super::desktop_folder_rw::serve_native(service,&mut socket,mode,original.account,original.local,&hosts).await
        }).map_err(|_|"Original native folder exchange unavailable");
    }
    let exchange=runtime.block_on(super::local_integration::own_data::open_desktop(service,peer.identity()))
        .map_err(|_|"Original application data owner unavailable")?;
    let mut socket=DesktopSocket::new(connection,peer);
    runtime.block_on(exchange.serve(&mut socket)).map_err(|_|"Resource exchange unavailable")
}

#[cfg(test)]
pub(super) fn desktop_identity_fixture(path: &str, uid: u32) -> DesktopOwnIdentity {
    DesktopOwnIdentity {
        namespace: "owned-app-v1:test-linux".into(),
        binding: "f".repeat(64),
        label: "MyCal".into(),
        known_mydl: uid == 0 && path == "/usr/bin/mydl-desktop",
        known_mycal: mycal_path(Path::new(path), uid),
        #[cfg(feature = "gallery-owner-review")]
        gallery: super::gallery_owner::linux(Path::new(path), uid, 0, 0o100755, *b"\x7fELF"),
        known_wikidict: false,
        known_mykb: false,
        known_myfm: false,
        known_control: false,
        known_mymail: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{process::Command, time::Duration};
    #[test]
    fn canonical_wikidict_privileged_install_only() {
        assert!(historical_wikidict_path(Path::new("/usr/bin/wikidict"), 0));
        assert!(!historical_wikidict_path(Path::new("/usr/bin/wikidict"), 1000));
        assert!(!historical_wikidict_path(Path::new("/usr/bin/wikidict-gui"), 0));
        assert!(!historical_wikidict_path(Path::new("/opt/wikidict"), 0));
    }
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
