//! Read the identity of an original Windows process and corroborate the far end
//! of an already admitted local pipe. Actual transport setup and user consent
//! belong to the owners that created the processes and pipe.
#![cfg(windows)]
#![deny(unsafe_op_in_unsafe_fn)]
use std::{
    io,
    mem::{size_of, zeroed},
    os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle},
    ptr,
};
use windows_sys::Win32::{
    Foundation::{ERROR_INSUFFICIENT_BUFFER, FILETIME, WAIT_FAILED, WAIT_TIMEOUT},
    Security::{
        GetLengthSid, GetTokenInformation, IsValidSid, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER,
        TokenElevation, TokenUser,
    },
    System::{
        Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId},
        Threading::{
            GetProcessId, GetProcessTimes, OpenProcess, OpenProcessToken,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        },
    },
};

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessIdentity {
    pid: u32,
    creation_filetime: u64,
    // Self-relative SID bytes copied from the kernel's TokenUser observation.
    user_sid: Vec<u8>,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "original Windows process identity unavailable",
    )
}
fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
fn live(process: BorrowedHandle<'_>) -> io::Result<()> {
    // SAFETY: process remains borrowed through the nonblocking call.
    match unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } {
        WAIT_TIMEOUT => Ok(()),
        WAIT_FAILED => Err(io::Error::last_os_error()),
        _ => Err(invalid()),
    }
}
pub fn process_is_elevated(process: BorrowedHandle<'_>) -> io::Result<bool> {
    live(process)?;
    let mut raw = ptr::null_mut();
    // SAFETY: borrowed process handle and a writable owned-token output slot.
    check(unsafe { OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &mut raw) })?;
    // SAFETY: successful OpenProcessToken returned one owned reference.
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut state = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut bytes = 0;
    let expected = size_of::<TOKEN_ELEVATION>() as u32;
    // SAFETY: TokenElevation writes at most the provided TOKEN_ELEVATION buffer.
    check(unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenElevation,
            (&raw mut state).cast(),
            expected,
            &mut bytes,
        )
    })?;
    if bytes != expected {
        return Err(invalid());
    }
    live(process)?;
    Ok(state.TokenIsElevated != 0)
}

pub fn current_process_is_elevated() -> io::Result<bool> {
    // SAFETY: GetCurrentProcess returns a pseudo-handle valid in this process.
    let process = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() };
    process_is_elevated(unsafe { BorrowedHandle::borrow_raw(process) })
}

fn user_sid(process: BorrowedHandle<'_>) -> io::Result<Vec<u8>> {
    let mut raw = ptr::null_mut();
    // SAFETY: process remains borrowed; successful OpenProcessToken returns one owned handle.
    check(unsafe { OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &mut raw) })?;
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut bytes = 0;
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            ptr::null_mut(),
            0,
            &mut bytes,
        )
    };
    if ok != 0
        || io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
        || (bytes as usize) < size_of::<TOKEN_USER>()
    {
        return Err(invalid());
    }
    // TokenUser contains an aligned header followed by its owned SID. Allocate
    // whole words, then validate the reported subrange before copying it.
    let mut storage = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    let capacity = bytes;
    check(unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            storage.as_mut_ptr().cast(),
            capacity,
            &mut bytes,
        )
    })?;
    if bytes > capacity || (bytes as usize) < size_of::<TOKEN_USER>() {
        return Err(invalid());
    }
    let sid = unsafe { (&*storage.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let offset = (sid as usize)
        .checked_sub(storage.as_ptr() as usize)
        .ok_or_else(invalid)?;
    let left = (bytes as usize).checked_sub(offset).ok_or_else(invalid)?;
    // The fixed SID header is eight bytes. SubAuthorityCount bounds the rest.
    if left < 8 {
        return Err(invalid());
    }
    let header = unsafe { std::slice::from_raw_parts(sid.cast::<u8>(), 8) };
    let len = 8 + 4 * usize::from(header[1]);
    if len > left || unsafe { IsValidSid(sid) } == 0 || unsafe { GetLengthSid(sid) } as usize != len
    {
        return Err(invalid());
    }
    Ok(unsafe { std::slice::from_raw_parts(sid.cast::<u8>(), len) }.to_vec())
}

impl ProcessIdentity {
    /// GUI obtains this from its original consent-launched Child; a PID from
    /// Hello or a process located by filename is not an input to this path.
    pub fn from_claim(pid: u32, creation_filetime: u64, user_sid: Vec<u8>) -> Self {
        Self {
            pid,
            creation_filetime,
            user_sid,
        }
    }
    pub fn parts(&self) -> (u32, u64, &[u8]) {
        (self.pid, self.creation_filetime, &self.user_sid)
    }
    pub fn current() -> io::Result<Self> {
        // The process pseudo-handle is valid throughout this call and must not be closed.
        let process = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() };
        Self::observe(unsafe { BorrowedHandle::borrow_raw(process) })
    }
    /// A denied process query is unresolved. A vacant PID, later generation,
    /// or a signaled handle for the original generation proves terminality.
    pub fn confirmed_exited(&self) -> io::Result<bool> {
        use windows_sys::Win32::Foundation::{
            ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT,
        };
        if self.pid <= 4
            || self.creation_filetime == 0
            || self.user_sid.is_empty()
            || self.user_sid.len() > 68
        {
            return Err(invalid());
        }
        // SAFETY: read-only process identity and synchronization access.
        let process = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                self.pid,
            )
        };
        if process.is_null() {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                Ok(true)
            } else {
                Err(error)
            };
        }
        // SAFETY: exact owned process handle returned by OpenProcess above.
        let process = unsafe { OwnedHandle::from_raw_handle(process) };
        let [mut created, mut exit, mut kernel, mut user]: [FILETIME; 4] = unsafe { zeroed() };
        // SAFETY: pinned process and writable FILETIMEs.
        check(unsafe {
            GetProcessTimes(
                process.as_raw_handle(),
                &mut created,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        })?;
        let observed = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        if observed != self.creation_filetime {
            return Ok(true);
        }
        // SAFETY: pinned original generation stays live as a HANDLE even after exit.
        match unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub fn observe(process: BorrowedHandle<'_>) -> io::Result<Self> {
        live(process)?;
        let pid = unsafe { GetProcessId(process.as_raw_handle()) };
        if pid == 0 {
            return Err(io::Error::last_os_error());
        }
        let [mut created, mut exit, mut kernel, mut user]: [FILETIME; 4] = unsafe { zeroed() };
        check(unsafe {
            GetProcessTimes(
                process.as_raw_handle(),
                &mut created,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        })?;
        let user_sid = user_sid(process)?;
        live(process)?;
        Ok(Self {
            pid,
            user_sid,
            creation_filetime: (u64::from(created.dwHighDateTime) << 32)
                | u64::from(created.dwLowDateTime),
        })
    }
}

/// The Provider owns this exact process handle until its operation is closed.
/// `expected` comes from the authenticated GUI bind for the original lease.
pub struct PinnedProcess {
    process: OwnedHandle,
    expected: ProcessIdentity,
}
impl PinnedProcess {
    pub fn open(expected: &ProcessIdentity) -> io::Result<Self> {
        if expected.pid == 0 || expected.user_sid.is_empty() || expected.user_sid.len() > 68 {
            return Err(invalid());
        }
        // SAFETY: read-only process identity and synchronizing access. No handle inheritance.
        let raw = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                expected.pid,
            )
        };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let process = unsafe { OwnedHandle::from_raw_handle(raw) };
        if ProcessIdentity::observe(process.as_handle())? != *expected {
            return Err(invalid());
        }
        Ok(Self {
            process,
            expected: expected.clone(),
        })
    }
    fn from_original(process: BorrowedHandle<'_>) -> io::Result<Self> {
        let process = process.try_clone_to_owned()?;
        let expected = ProcessIdentity::observe(process.as_handle())?;
        Ok(Self { process, expected })
    }
    pub fn check_live(&self) -> io::Result<()> {
        live(self.process.as_handle())
    }
    fn check_peer(&self, peer: u32) -> io::Result<()> {
        if peer != self.expected.pid
            || ProcessIdentity::observe(self.process.as_handle())? != self.expected
        {
            return Err(invalid());
        }
        Ok(())
    }
    /// For the server end of a *local-only* instance created after this pin.
    pub fn check_connected_client(&self, pipe: BorrowedHandle<'_>) -> io::Result<()> {
        self.check_live()?;
        let mut peer = 0;
        check(unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut peer) })?;
        self.check_peer(peer)
    }
    /// Companion check on the helper's connected local pipe client, before Hello.
    pub fn check_connected_server(&self, pipe: BorrowedHandle<'_>) -> io::Result<()> {
        self.check_live()?;
        let mut peer = 0;
        check(unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut peer) })?;
        self.check_peer(peer)
    }
}
mod pipe;
pub use pipe::{
    ConnectedHelper, ConnectedProvider, PendingPipe, PipeName, ProviderRecoveryPipeProbe,
};

mod journal_files;
mod journal_record;
pub use journal_files::{JournalDiagnostic, JournalFiles, JournalSnapshot};
pub use journal_record::DraftStatus;
