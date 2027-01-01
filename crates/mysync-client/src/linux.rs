// SPDX-License-Identifier: MIT
use centeral_sdk::{
    Endpoint,
    conditional_kv::{MAX_KEY_BYTES, MAX_VALUE_BYTES},
    default_endpoint_path, owned_resource_socket_path,
    resource_exchange::{self as wire, Identity, OwnDataOperationRef, Reply},
};
use socket2::{Domain, SockAddr, Socket, Type};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::fd::AsRawFd,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    ptr,
    sync::{
        Mutex, TryLockError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[path = "vault.rs"]
mod vault;
pub use vault::{mysync_v1_vault_exchange, mysync_v1_vault_identity};

const ABI_VERSION: u32 = 1;
const MAX_ENDPOINT_BYTES: u64 = 4096;
const DEADLINE: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Ok = 0,
    Absent = 1,
    Rejected = 2,
    Unknown = 3,
    Unavailable = 4,
    Invalid = 5,
    Cancelled = 6,
    AccountChanged = 7,
    Busy = 8,
    Internal = 9,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MysyncSlice {
    pub data: *const u8,
    pub len: usize,
}
#[repr(C)]
pub struct MysyncIdentity {
    pub account: [u8; 64],
    pub device: [u8; 64],
}
pub struct MysyncClient {
    path: PathBuf,
    generation: File,
    identity: Identity,
}
pub struct MysyncBuffer(Vec<u8>);
pub struct MysyncRoster(Vec<[u8; 64]>);

/// One-use cancellation token, independently owned by the caller.
pub struct MysyncCancel {
    requested: AtomicBool,
    used: AtomicBool,
    active: Mutex<Option<UnixStream>>,
}

impl MysyncCancel {
    fn new() -> Self {
        Self {
            requested: AtomicBool::new(false),
            used: AtomicBool::new(false),
            active: Mutex::new(None),
        }
    }
    fn check(&self) -> Result<(), Status> {
        if self.requested.load(Ordering::Acquire) {
            Err(Status::Cancelled)
        } else {
            Ok(())
        }
    }
    fn start(&self) -> Result<(), Status> {
        if self.used.swap(true, Ordering::AcqRel) {
            return Err(Status::Busy);
        }
        self.check()
    }
    fn request(&self) {
        self.requested.store(true, Ordering::Release);
        if let Some(stream) = self
            .active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
    fn attach(&self, stream: &UnixStream) -> Result<(), Status> {
        let copy = stream.try_clone().map_err(|_| Status::Unavailable)?;
        let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
        self.check()?;
        *active = Some(copy);
        Ok(())
    }
    fn detach(&self) {
        self.active.lock().unwrap_or_else(|p| p.into_inner()).take();
    }
}
struct Call<'a>(Option<&'a MysyncCancel>);
impl<'a> Call<'a> {
    fn new(cancel: Option<&'a MysyncCancel>) -> Result<Self, Status> {
        if let Some(token) = cancel {
            token.start()?;
        }
        Ok(Self(cancel))
    }
    fn check(&self) -> Result<(), Status> {
        self.0.map_or(Ok(()), MysyncCancel::check)
    }
    fn before_send(&self) -> Status {
        self.check().err().unwrap_or(Status::Unavailable)
    }
    fn attach(&self, stream: &UnixStream) -> Result<(), Status> {
        self.0.map_or(Ok(()), |token| token.attach(stream))
    }
}
impl Drop for Call<'_> {
    fn drop(&mut self) {
        if let Some(token) = self.0 {
            token.detach();
        }
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn uid() -> u32 {
    unsafe { libc::geteuid() }
}

fn endpoint_path() -> Result<PathBuf, Status> {
    // Public ABI does not consult the SDK's ambient temporary-dir fallback.
    if !["XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "HOME"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| Path::new(&value).is_absolute()))
    {
        return Err(Status::Unavailable);
    }
    let ep = default_endpoint_path();
    if !ep.is_absolute() {
        return Err(Status::Unavailable);
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(&ep)
        .map_err(|_| Status::Unavailable)?;
    let meta = file.metadata().map_err(|_| Status::Unavailable)?;
    if !meta.is_file()
        || meta.uid() != uid()
        || meta.mode() & 0o077 != 0
        || meta.len() > MAX_ENDPOINT_BYTES
    {
        return Err(Status::Unavailable);
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_ENDPOINT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Status::Unavailable)?;
    if bytes.len() as u64 > MAX_ENDPOINT_BYTES {
        return Err(Status::Unavailable);
    }
    let endpoint: Endpoint = serde_json::from_slice(&bytes).map_err(|_| Status::Unavailable)?;
    if !valid_id(&endpoint.token) || endpoint.port == 0 {
        return Err(Status::Unavailable);
    }
    owned_resource_socket_path(&ep, &endpoint.token).map_err(|_| Status::Unavailable)
}
fn socket_metadata_identity(m: &fs::Metadata) -> Result<(u64, u64), Status> {
    if !m.file_type().is_socket() || m.uid() != uid() || m.mode() & 0o077 != 0 {
        return Err(Status::Unavailable);
    }
    Ok((m.dev(), m.ino()))
}
fn socket_identity(path: &Path) -> Result<(u64, u64), Status> {
    socket_metadata_identity(&fs::symlink_metadata(path).map_err(|_| Status::Unavailable)?)
}
fn generation_identity(file: &File) -> Result<(u64, u64), Status> {
    socket_metadata_identity(&file.metadata().map_err(|_| Status::Unavailable)?)
}
fn capture_generation(path: &Path) -> Result<File, Status> {
    // Hold an actual inode reference throughout the immutable client lifetime.
    // An unlinked inode cannot be reused for a different listener while held.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| Status::Unavailable)?;
    if generation_identity(&file)? != socket_identity(path)? {
        return Err(Status::Unavailable);
    }
    Ok(file)
}
fn verify_peer(stream: &UnixStream) -> Result<(), Status> {
    let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if status != 0
        || len as usize != std::mem::size_of::<libc::ucred>()
        || credentials.uid != uid()
        || credentials.pid <= 0
    {
        return Err(Status::Unavailable);
    }
    Ok(())
}
struct DeadlineStream {
    stream: UnixStream,
    deadline: Option<Instant>,
}
impl DeadlineStream {
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }
    fn remaining(&self) -> io::Result<Option<Duration>> {
        let Some(deadline) = self.deadline else {
            return Ok(None);
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            Err(io::Error::new(io::ErrorKind::TimedOut, "Resource deadline"))
        } else {
            Ok(Some(remaining))
        }
    }
}
impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(self.remaining()?)?;
        self.stream.read(buf)
    }
}
impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(self.remaining()?)?;
        self.stream.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.remaining()?;
        self.stream.flush()
    }
}
fn connect(path: &Path, generation: &File, call: &Call<'_>) -> Result<DeadlineStream, Status> {
    call.check()?;
    let deadline = Instant::now() + DEADLINE;
    let original = generation_identity(generation)?;
    if socket_identity(path)? != original {
        return Err(Status::Unavailable);
    }
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None).map_err(|_| call.before_send())?;
    let address = SockAddr::unix(path).map_err(|_| Status::Unavailable)?;
    socket
        .connect_timeout(&address, CONNECT_TIMEOUT)
        .map_err(|_| call.before_send())?;
    let stream: UnixStream = socket.into();
    if socket_identity(path)? != original || generation_identity(generation)? != original {
        return Err(Status::Unavailable);
    }
    verify_peer(&stream)?;
    call.attach(&stream)?;
    Ok(DeadlineStream {
        stream,
        deadline: Some(deadline),
    })
}
fn open_client(call: &Call<'_>) -> Result<MysyncClient, Status> {
    open_path(endpoint_path()?, call)
}
fn open_path(path: PathBuf, call: &Call<'_>) -> Result<MysyncClient, Status> {
    let generation = capture_generation(&path)?;
    let mut stream = connect(&path, &generation, call)?;
    let identity = wire::read_identity(&mut stream).map_err(|_| call.before_send())?;
    call.check()?;
    wire::write_confirmation(&mut stream, wire::IDENTITY_ONLY, None)
        .map_err(|_| call.before_send())?;
    Ok(MysyncClient {
        path,
        generation,
        identity,
    })
}
fn confirmed_session(
    client: &MysyncClient,
    call: &Call<'_>,
    mode: u8,
) -> Result<DeadlineStream, Status> {
    let mut stream = connect(&client.path, &client.generation, call)?;
    let identity = wire::read_identity(&mut stream).map_err(|_| call.before_send())?;
    if identity != client.identity {
        return Err(Status::AccountChanged);
    }
    call.check()?;
    wire::write_confirmation(&mut stream, mode, Some(&identity.account))
        .map_err(|_| call.before_send())?;
    call.check()?;
    Ok(stream)
}
// A retained operation owns one authenticated connection and never reopens it.
// The caller controls bounded frame deadlines; idle host receive may block
// until the independently owned cancellation token shuts down this socket.
struct RetainedSession {
    path: PathBuf,
    generation: File,
    stream: Mutex<Option<DeadlineStream>>,
}
impl RetainedSession {
    fn new(client: &MysyncClient, stream: DeadlineStream) -> Result<Self, Status> {
        Ok(Self {
            path: client.path.clone(),
            generation: client
                .generation
                .try_clone()
                .map_err(|_| Status::Unavailable)?,
            stream: Mutex::new(Some(stream)),
        })
    }
    fn with_command<T>(
        &self,
        cancel: Option<&MysyncCancel>,
        deadline: Option<Duration>,
        run: impl FnOnce(&mut DeadlineStream, &Call<'_>) -> (Result<T, Status>, bool),
    ) -> Result<T, Status> {
        let mut guard = match self.stream.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return Err(Status::Busy),
            Err(TryLockError::Poisoned(error)) => {
                error.into_inner().take();
                return Err(Status::Internal);
            }
        };
        let stream = guard.as_mut().ok_or(Status::Unavailable)?;
        if generation_identity(&self.generation)
            .ok()
            .zip(socket_identity(&self.path).ok())
            .is_none_or(|(original, current)| original != current)
        {
            guard.take();
            return Err(Status::Unavailable);
        }
        let call = Call::new(cancel)?;
        call.attach(&stream.stream)?;
        stream.set_deadline(deadline.map(|duration| Instant::now() + duration));
        let (result, keep) = run(stream, &call);
        if !keep {
            guard.take();
        }
        result
    }
}
mod control;
pub use control::*;
mod folders;
pub use folders::*;

fn request(
    client: &MysyncClient,
    call: &Call<'_>,
    op: OwnDataOperationRef<'_>,
) -> Result<Reply, Status> {
    let mut stream = confirmed_session(client, call, wire::ORDINARY_OWN_DATA)?;
    // Once the request starts, even a cancellation or broken reply cannot
    // establish that a write was not committed. Never retry automatically.
    op.write(&mut stream).map_err(|_| Status::Unknown)?;
    let reply = if matches!(op, OwnDataOperationRef::Describe { .. }) {
        complete_reply_bounded(&mut stream, 768)
    } else {
        complete_reply(&mut stream)
    };
    Ok(if call.check().is_err() {
        Reply::Unknown
    } else {
        reply
    })
}
fn complete_reply(stream: &mut DeadlineStream) -> Reply {
    complete_reply_bounded(stream, MAX_VALUE_BYTES)
}
fn complete_reply_bounded(stream: &mut DeadlineStream, max: usize) -> Reply {
    let reply = wire::read_reply_bounded(stream, max);
    if reply == Reply::Unknown {
        return reply;
    }
    // Exactly one response frame followed by true EOF. A cancellation may
    // locally force EOF, so the caller also checks the original cancel token.
    let mut trailing = [0];
    match stream.read(&mut trailing) {
        Ok(0) => reply,
        _ => Reply::Unknown,
    }
}

fn ffi(f: impl FnOnce() -> Status) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(Status::Internal) as i32
}
unsafe fn slice<'a>(input: MysyncSlice, max: usize) -> Result<&'a [u8], Status> {
    if input.len > max {
        return Err(Status::Invalid);
    }
    if input.len == 0 {
        return if input.data.is_null() {
            Ok(&[])
        } else {
            Err(Status::Invalid)
        };
    }
    if input.data.is_null() {
        return Err(Status::Invalid);
    }
    // The C ABI requires caller-owned readable data for the call duration.
    Ok(unsafe { std::slice::from_raw_parts(input.data, input.len) })
}
unsafe fn text<'a>(input: MysyncSlice, max: usize) -> Result<&'a str, Status> {
    let input = unsafe { slice(input, max) }?;
    let value = std::str::from_utf8(input).map_err(|_| Status::Invalid)?;
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(Status::Invalid);
    }
    Ok(value)
}
unsafe fn resource(input: MysyncSlice) -> Result<String, Status> {
    let value = unsafe { text(input, 128) }?;
    wire::resource_id(value).map_err(|_| Status::Invalid)
}
fn mutation_result(reply: Reply) -> Status {
    match reply {
        Reply::Applied => Status::Ok,
        Reply::Rejected => Status::Rejected,
        _ => Status::Unknown,
    }
}
unsafe fn value_result(reply: Reply, out: *mut *mut MysyncBuffer, allow_absent: bool) -> Status {
    match reply {
        Reply::Value(value) => {
            unsafe {
                *out = Box::into_raw(Box::new(MysyncBuffer(value)));
            }
            Status::Ok
        }
        Reply::Absent if allow_absent => Status::Absent,
        Reply::Rejected => Status::Rejected,
        _ => Status::Unknown,
    }
}
fn parse_roster(value: Vec<u8>, local: &str) -> Result<MysyncRoster, Status> {
    if value.len() < 2 {
        return Err(Status::Unknown);
    }
    let count = u16::from_be_bytes([value[0], value[1]]) as usize;
    if !(1..=128).contains(&count) || value.len() != 2 + count * 64 {
        return Err(Status::Unknown);
    }
    let mut rows = Vec::with_capacity(count);
    for bytes in value[2..].chunks_exact(64) {
        let id = std::str::from_utf8(bytes).map_err(|_| Status::Unknown)?;
        if !valid_id(id) {
            return Err(Status::Unknown);
        }
        let row: [u8; 64] = bytes.try_into().map_err(|_| Status::Unknown)?;
        if rows.last().is_some_and(|prior| prior >= &row) {
            return Err(Status::Unknown);
        }
        rows.push(row);
    }
    if !rows.iter().any(|row| row.as_slice() == local.as_bytes()) {
        return Err(Status::Unknown);
    }
    Ok(MysyncRoster(rows))
}

#[unsafe(no_mangle)]
pub extern "C" fn mysync_v1_abi_version() -> u32 {
    ABI_VERSION
}
#[unsafe(no_mangle)]
pub extern "C" fn mysync_v1_cancel_new() -> *mut MysyncCancel {
    Box::into_raw(Box::new(MysyncCancel::new()))
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_cancel_request(cancel: *mut MysyncCancel) {
    if let Some(token) = unsafe { cancel.as_ref() } {
        token.request();
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_cancel_free(cancel: *mut MysyncCancel) {
    if !cancel.is_null() {
        drop(unsafe { Box::from_raw(cancel) });
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_client_open(
    cancel: *mut MysyncCancel,
    out: *mut *mut MysyncClient,
    identity: *mut MysyncIdentity,
) -> i32 {
    ffi(|| {
        unsafe {
            if !out.is_null() {
                *out = ptr::null_mut();
            }
            if !identity.is_null() {
                *identity = MysyncIdentity {
                    account: [0; 64],
                    device: [0; 64],
                };
            }
        }
        if out.is_null() || identity.is_null() {
            return Status::Invalid;
        }
        let call = match Call::new(unsafe { cancel.as_ref() }) {
            Ok(call) => call,
            Err(status) => return status,
        };
        let client = match open_client(&call) {
            Ok(client) => client,
            Err(status) => return status,
        };
        if call.check().is_err() {
            return Status::Cancelled;
        }
        let account = client
            .identity
            .account
            .as_bytes()
            .try_into()
            .expect("validated identity");
        let device = client
            .identity
            .local_device
            .as_bytes()
            .try_into()
            .expect("validated identity");
        unsafe {
            *identity = MysyncIdentity { account, device };
            *out = Box::into_raw(Box::new(client));
        }
        Status::Ok
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_client_free(client: *mut MysyncClient) {
    if !client.is_null() {
        drop(unsafe { Box::from_raw(client) });
    }
}

macro_rules! get_or_return {
    ($expr:expr) => {
        match $expr {
            Ok(v) => v,
            Err(status) => return status,
        }
    };
}
macro_rules! require_client {
    ($client:ident) => {
        match unsafe { $client.as_ref() } {
            Some(v) => v,
            None => return Status::Invalid,
        }
    };
}
mod mail_owner;

mod control_file;
pub use control_file::*;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_keyboard_offer(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    proof: MysyncSlice,
) -> i32 {
    ffi(|| {
        let client = require_client!(client);
        let proof = get_or_return!(unsafe { slice(proof, 128) });
        if proof.len() != 128
            || !proof
                .iter()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        {
            return Status::Invalid;
        }
        let call = get_or_return!(Call::new(unsafe { cancel.as_ref() }));
        let mut stream = get_or_return!(confirmed_session(client, &call, wire::KEYBOARD_OFFER));
        // Server requires exact EOF before performing the offer. This half-close
        // still permits the original transport's single response.
        if stream.write_all(proof).is_err()
            || stream.stream.shutdown(std::net::Shutdown::Write).is_err()
        {
            return Status::Unknown;
        }
        let reply = complete_reply(&mut stream);
        if call.check().is_err() {
            return Status::Unknown;
        }
        match reply {
            Reply::Applied => Status::Ok,
            Reply::Absent => Status::Absent,
            Reply::Rejected => Status::Rejected,
            _ => Status::Unknown,
        }
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_resource_register(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    id: MysyncSlice,
    label: MysyncSlice,
) -> i32 {
    ffi(|| {
        let client = require_client!(client);
        let id = get_or_return!(unsafe { resource(id) });
        let label = get_or_return!(unsafe { text(label, 128) });
        let call = get_or_return!(Call::new(unsafe { cancel.as_ref() }));
        mutation_result(get_or_return!(request(
            client,
            &call,
            OwnDataOperationRef::Register { id: &id, label }
        )))
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_resource_describe(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    id: MysyncSlice,
    out: *mut *mut MysyncBuffer,
) -> i32 {
    ffi(|| {
        if out.is_null() {
            return Status::Invalid;
        }
        unsafe {
            *out = ptr::null_mut();
        }
        let client = require_client!(client);
        let id = get_or_return!(unsafe { resource(id) });
        let call = get_or_return!(Call::new(unsafe { cancel.as_ref() }));
        let reply = get_or_return!(request(
            client,
            &call,
            OwnDataOperationRef::Describe { id: &id }
        ));
        // Clients decode the body and must verify their expected family and scope.
        if matches!(&reply, Reply::Value(value) if !value.starts_with(b"ODR1")) {
            return Status::Unknown;
        }
        unsafe { value_result(reply, out, false) }
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_resource_get(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    id: MysyncSlice,
    key: MysyncSlice,
    out: *mut *mut MysyncBuffer,
) -> i32 {
    ffi(|| {
        if out.is_null() {
            return Status::Invalid;
        }
        unsafe {
            *out = ptr::null_mut();
        }
        let client = require_client!(client);
        let id = get_or_return!(unsafe { resource(id) });
        let key = get_or_return!(unsafe { text(key, MAX_KEY_BYTES) });
        let call = get_or_return!(Call::new(unsafe { cancel.as_ref() }));
        unsafe {
            value_result(
                get_or_return!(request(
                    client,
                    &call,
                    OwnDataOperationRef::Get { id: &id, key }
                )),
                out,
                true,
            )
        }
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_resource_put(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    id: MysyncSlice,
    key: MysyncSlice,
    value: MysyncSlice,
) -> i32 {
    ffi(|| {
        let client = require_client!(client);
        let id = get_or_return!(unsafe { resource(id) });
        let key = get_or_return!(unsafe { text(key, MAX_KEY_BYTES) });
        let value = get_or_return!(unsafe { slice(value, MAX_VALUE_BYTES) });
        let call = get_or_return!(Call::new(unsafe { cancel.as_ref() }));
        mutation_result(get_or_return!(request(
            client,
            &call,
            OwnDataOperationRef::Put {
                id: &id,
                key,
                value
            }
        )))
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_resource_delete(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    id: MysyncSlice,
    key: MysyncSlice,
) -> i32 {
    ffi(|| {
        let client = require_client!(client);
        let id = get_or_return!(unsafe { resource(id) });
        let key = get_or_return!(unsafe { text(key, MAX_KEY_BYTES) });
        let call = get_or_return!(Call::new(unsafe { cancel.as_ref() }));
        mutation_result(get_or_return!(request(
            client,
            &call,
            OwnDataOperationRef::Delete { id: &id, key }
        )))
    })
}
unsafe fn seal_open(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    id: MysyncSlice,
    value: MysyncSlice,
    out: *mut *mut MysyncBuffer,
    seal: bool,
) -> i32 {
    ffi(|| {
        if out.is_null() {
            return Status::Invalid;
        }
        unsafe {
            *out = ptr::null_mut();
        }
        let client = require_client!(client);
        let id = get_or_return!(unsafe { resource(id) });
        let value = get_or_return!(unsafe { slice(value, MAX_VALUE_BYTES) });
        if !seal && value.is_empty() {
            return Status::Invalid;
        }
        let call = get_or_return!(Call::new(unsafe { cancel.as_ref() }));
        let op = if seal {
            OwnDataOperationRef::Seal { id: &id, value }
        } else {
            OwnDataOperationRef::Open { id: &id, value }
        };
        unsafe { value_result(get_or_return!(request(client, &call, op)), out, false) }
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_resource_seal(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    id: MysyncSlice,
    value: MysyncSlice,
    out: *mut *mut MysyncBuffer,
) -> i32 {
    unsafe { seal_open(client, cancel, id, value, out, true) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_resource_open(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    id: MysyncSlice,
    value: MysyncSlice,
    out: *mut *mut MysyncBuffer,
) -> i32 {
    unsafe { seal_open(client, cancel, id, value, out, false) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_buffer_data(buffer: *const MysyncBuffer) -> *const u8 {
    unsafe { buffer.as_ref() }
        .filter(|b| !b.0.is_empty())
        .map_or(ptr::null(), |b| b.0.as_ptr())
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_buffer_len(buffer: *const MysyncBuffer) -> usize {
    unsafe { buffer.as_ref() }.map_or(0, |b| b.0.len())
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_buffer_free(buffer: *mut MysyncBuffer) {
    if !buffer.is_null() {
        drop(unsafe { Box::from_raw(buffer) });
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_roster(
    client: *const MysyncClient,
    cancel: *mut MysyncCancel,
    out: *mut *mut MysyncRoster,
) -> i32 {
    ffi(|| {
        if out.is_null() {
            return Status::Invalid;
        }
        unsafe {
            *out = ptr::null_mut();
        }
        let client = require_client!(client);
        let call = get_or_return!(Call::new(unsafe { cancel.as_ref() }));
        match get_or_return!(request(client, &call, OwnDataOperationRef::Roster)) {
            Reply::Value(value) => {
                let roster = get_or_return!(parse_roster(value, &client.identity.local_device));
                unsafe {
                    *out = Box::into_raw(Box::new(roster));
                }
                Status::Ok
            }
            Reply::Rejected => Status::Rejected,
            _ => Status::Unknown,
        }
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_roster_len(roster: *const MysyncRoster) -> usize {
    unsafe { roster.as_ref() }.map_or(0, |r| r.0.len())
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_roster_id(
    roster: *const MysyncRoster,
    index: usize,
    out: *mut u8,
) -> i32 {
    ffi(|| {
        if out.is_null() {
            return Status::Invalid;
        }
        unsafe {
            ptr::write_bytes(out, 0, 64);
        }
        let Some(row) = unsafe { roster.as_ref() }.and_then(|r| r.0.get(index)) else {
            return Status::Invalid;
        };
        unsafe {
            ptr::copy_nonoverlapping(row.as_ptr(), out, 64);
        }
        Status::Ok
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_roster_free(roster: *mut MysyncRoster) {
    if !roster.is_null() {
        drop(unsafe { Box::from_raw(roster) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::{fs::PermissionsExt, net::UnixListener},
        sync::{Arc, mpsc},
        thread,
    };
    use wire::OwnDataOperation;

    fn identity() -> Identity {
        Identity {
            account: "a".repeat(64),
            local_device: "b".repeat(64),
        }
    }
    fn listener(root: &Path) -> (PathBuf, UnixListener) {
        let path = root.join("resource.sock");
        let listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        (path, listener)
    }
    fn accept(listener: &UnixListener, identity: &Identity) -> UnixStream {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        wire::write_identity(&mut stream, &identity.account, &identity.local_device).unwrap();
        stream
    }
    fn session(path: PathBuf) -> MysyncClient {
        MysyncClient {
            generation: capture_generation(&path).unwrap(),
            path,
            identity: identity(),
        }
    }

    #[test]
    fn describe_uses_live_owner_without_registration_or_kv() {
        let root = tempfile::tempdir().unwrap();
        let (path, listener) = listener(root.path());
        let mut description =
            b"ODR1\x01\0\0\0\x01\0\x14app.itsmesamey.mycal\0\x04test\x01".to_vec();
        description.extend([b's'; 32]);
        description.extend(b"\x08mycal-v1\0");
        let replies = [
            Reply::Value(description.clone()),
            Reply::Rejected,
            Reply::Absent,
            Reply::Value(b"other".to_vec()),
            Reply::Value([b"ODR1".as_slice(), &[0; 765]].concat()),
        ];
        let actor = thread::spawn(move || {
            let id = identity();
            for reply in replies {
                let mut stream = accept(&listener, &id);
                assert!(
                    wire::read_confirmation(&mut stream, wire::ORDINARY_OWN_DATA, &id.account)
                        .unwrap()
                );
                assert_eq!(
                    wire::read_operation(&mut stream).unwrap(),
                    OwnDataOperation::Describe {
                        id: "account-only-v1:mycal-v1".into()
                    }
                );
                let mut frame = Vec::new();
                wire::write_reply(&mut frame, &reply).unwrap();
                stream.write_all(&frame).unwrap();
            }
        });
        let client = session(path);
        let resource = b"mycal-v1";
        let id = MysyncSlice {
            data: resource.as_ptr(),
            len: resource.len(),
        };
        for status in [
            Status::Ok,
            Status::Rejected,
            Status::Unknown,
            Status::Unknown,
            Status::Unknown,
        ] {
            let mut out = ptr::dangling_mut();
            let result =
                unsafe { mysync_v1_resource_describe(&client, ptr::null_mut(), id, &mut out) };
            assert_eq!(result, status as i32);
            if status == Status::Ok {
                assert!(!out.is_null());
                assert_eq!(unsafe { &(*out).0 }, &description);
                unsafe { mysync_v1_buffer_free(out) };
            } else {
                assert!(out.is_null());
            }
        }
        actor.join().unwrap();
    }

    #[test]
    fn ordinary_identity_pin_and_exact_borrowed_put_get() {
        let root = tempfile::tempdir().unwrap();
        let (path, listener) = listener(root.path());
        let actor = thread::spawn(move || {
            let id = identity();
            let mut stream = accept(&listener, &id);
            assert!(
                !wire::read_confirmation(&mut stream, wire::ORDINARY_OWN_DATA, &id.account)
                    .unwrap()
            );
            drop(stream);
            let mut stream = accept(&listener, &id);
            assert!(
                wire::read_confirmation(&mut stream, wire::ORDINARY_OWN_DATA, &id.account).unwrap()
            );
            assert_eq!(
                wire::read_operation(&mut stream).unwrap(),
                OwnDataOperation::Put {
                    id: "account-only-v1:learning-v1".into(),
                    key: "v1/page".into(),
                    value: vec![0, 255, 42]
                }
            );
            wire::write_reply(&mut stream, &Reply::Applied).unwrap();
            drop(stream);
            let mut stream = accept(&listener, &id);
            assert!(
                wire::read_confirmation(&mut stream, wire::ORDINARY_OWN_DATA, &id.account).unwrap()
            );
            assert_eq!(
                wire::read_operation(&mut stream).unwrap(),
                OwnDataOperation::Get {
                    id: "account-only-v1:learning-v1".into(),
                    key: "v1/page".into()
                }
            );
            wire::write_reply(&mut stream, &Reply::Value(vec![0, 255, 42])).unwrap();
        });
        let client = open_path(path, &Call::new(None).unwrap()).unwrap();
        assert_eq!(client.identity, identity());
        let id = "account-only-v1:learning-v1";
        assert_eq!(
            request(
                &client,
                &Call::new(None).unwrap(),
                OwnDataOperationRef::Put {
                    id,
                    key: "v1/page",
                    value: &[0, 255, 42]
                }
            )
            .unwrap(),
            Reply::Applied
        );
        assert_eq!(
            request(
                &client,
                &Call::new(None).unwrap(),
                OwnDataOperationRef::Get { id, key: "v1/page" }
            )
            .unwrap(),
            Reply::Value(vec![0, 255, 42])
        );
        actor.join().unwrap();
    }

    #[test]
    fn changed_account_refuses_before_confirmation_and_operation() {
        let root = tempfile::tempdir().unwrap();
        let (path, listener) = listener(root.path());
        let actor = thread::spawn(move || {
            let changed = Identity {
                account: "c".repeat(64),
                ..identity()
            };
            let mut stream = accept(&listener, &changed);
            let mut one = [0];
            assert_eq!(stream.read(&mut one).unwrap(), 0);
        });
        let client = session(path);
        assert_eq!(
            request(
                &client,
                &Call::new(None).unwrap(),
                OwnDataOperationRef::Roster
            )
            .unwrap_err(),
            Status::AccountChanged
        );
        actor.join().unwrap();
    }

    #[test]
    fn cancellation_before_send_and_unknown_after_original_write() {
        let root = tempfile::tempdir().unwrap();
        let (path, listener) = listener(root.path());
        let unused = MysyncCancel::new();
        unused.request();
        assert!(matches!(Call::new(Some(&unused)), Err(Status::Cancelled)));
        let token = Arc::new(MysyncCancel::new());
        let (sent, received) = mpsc::channel();
        let actor = thread::spawn(move || {
            let id = identity();
            let mut stream = accept(&listener, &id);
            assert!(
                wire::read_confirmation(&mut stream, wire::ORDINARY_OWN_DATA, &id.account).unwrap()
            );
            assert!(matches!(
                wire::read_operation(&mut stream).unwrap(),
                OwnDataOperation::Put { .. }
            ));
            sent.send(()).unwrap();
            let mut one = [0];
            assert_eq!(stream.read(&mut one).unwrap(), 0); // original fd retired; no replay
        });
        let client = session(path);
        let other = token.clone();
        let worker = thread::spawn(move || {
            let call = Call::new(Some(&other)).unwrap();
            request(
                &client,
                &call,
                OwnDataOperationRef::Put {
                    id: "account-only-v1:settings",
                    key: "x",
                    value: &[7],
                },
            )
            .unwrap()
        });
        received.recv_timeout(Duration::from_secs(5)).unwrap();
        token.request();
        assert_eq!(worker.join().unwrap(), Reply::Unknown);
        actor.join().unwrap();
        assert!(matches!(Call::new(Some(&token)), Err(Status::Busy)));
    }

    #[test]
    fn roster_and_buffer_abi_preserve_exact_empty_and_absent() {
        let local = "b".repeat(64);
        let mut wire = 2u16.to_be_bytes().to_vec();
        wire.extend("a".repeat(64).as_bytes());
        wire.extend(local.as_bytes());
        let roster = parse_roster(wire.clone(), &local).unwrap();
        assert_eq!(roster.0.len(), 2);
        assert_eq!(roster.0[1].as_slice(), local.as_bytes());
        assert!(parse_roster(wire, "c".repeat(64).as_str()).is_err());
        let mut dup = 2u16.to_be_bytes().to_vec();
        dup.extend(local.as_bytes());
        dup.extend(local.as_bytes());
        assert!(parse_roster(dup, &local).is_err());
        unsafe {
            let mut out = ptr::null_mut();
            assert_eq!(
                value_result(Reply::Value(vec![0, 255]), &mut out, true),
                Status::Ok
            );
            assert_eq!(mysync_v1_buffer_len(out), 2);
            assert_eq!(
                std::slice::from_raw_parts(mysync_v1_buffer_data(out), 2),
                [0, 255]
            );
            mysync_v1_buffer_free(out);
            out = ptr::null_mut();
            assert_eq!(
                value_result(Reply::Value(vec![]), &mut out, true),
                Status::Ok
            );
            assert!(!out.is_null() && mysync_v1_buffer_len(out) == 0);
            mysync_v1_buffer_free(out);
            out = ptr::null_mut();
            assert_eq!(value_result(Reply::Absent, &mut out, true), Status::Absent);
            assert!(out.is_null());
            assert_eq!(
                value_result(Reply::Absent, &mut out, false),
                Status::Unknown
            );
        }
    }
}
