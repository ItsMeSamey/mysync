//! Retained macOS task identities for cleanup of an owned terminal session.
//!
//! Raw platform calls stay at process-wrap's OS boundary. Apple's libproc
//! interface is private/subject to change; task_name_for_pid is marked obsolete.
//! The newer audit-token signal API is resolved at runtime so older systems
//! return Unsupported without preventing the application from launching.
use ::std::ffi::{c_char, c_int, c_void};
use ::std::io;
use ::std::mem::{size_of, size_of_val};
use ::std::sync::OnceLock;

const TASK_AUDIT_TOKEN: c_int = 15;
const MACH_PORT_TYPE_DEAD_NAME: u32 = 1 << 20;
const PROC_ALL_PIDS: u32 = 1;
const ESRCH: c_int = 3;
const MAX_PIDS: usize = 1 << 20;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct AuditToken {
    words: [u32; 8],
}

impl AuditToken {
    fn identity(self) -> [u32; 2] {
        [self.words[5], self.words[7]]
    }
}

unsafe extern "C" {
    static mach_task_self_: u32;
    fn task_name_for_pid(task: u32, pid: c_int, name: *mut u32) -> c_int;
    fn task_info(task: u32, flavor: c_int, info: *mut c_int, count: *mut u32) -> c_int;
    fn mach_port_type(task: u32, name: u32, kind: *mut u32) -> c_int;
    fn mach_port_deallocate(task: u32, name: u32) -> c_int;
    fn proc_listpids(kind: u32, info: u32, buffer: *mut c_void, bytes: c_int) -> c_int;
    fn proc_pidinfo(
        pid: c_int,
        flavor: c_int,
        arg: u64,
        buffer: *mut c_void,
        bytes: c_int,
    ) -> c_int;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn getsid(pid: c_int) -> c_int;
}

type SignalWithAuditToken = unsafe extern "C" fn(*mut AuditToken, c_int) -> c_int;

fn signal_api() -> io::Result<SignalWithAuditToken> {
    static API: OnceLock<Option<SignalWithAuditToken>> = OnceLock::new();
    API.get_or_init(|| {
        // SAFETY: RTLD_DEFAULT is the documented macOS lookup handle. The NUL-
        // terminated constant names a libSystem function with this SDK ABI;
        // libSystem stays loaded for the process lifetime. A missing symbol is
        // a normal unsupported capability, never a numeric-signal fallback.
        let address = unsafe {
            dlsym((-2isize) as *mut c_void, c"proc_signal_with_audittoken".as_ptr())
        };
        if address.is_null() {
            None
        } else {
            // SAFETY: a non-null result for that exact function name has the
            // declared C ABI, as bound by libproc.h in the installed SDK.
            Some(unsafe { ::std::mem::transmute::<*mut c_void, SignalWithAuditToken>(address) })
        }
    })
    .as_ref()
    .copied()
    .ok_or_else(|| io::Error::new(
        io::ErrorKind::Unsupported,
        "Interactive terminal hosting is not available on this macOS version; connecting to other hosts is supported",
    ))
}

/// Check that identity-bound signaling is available without sending a signal.
/// The host calls this before publishing a listener or starting a shell.
pub fn check_available() -> io::Result<()> {
    let _ = signal_api()?;
    Ok(())
}

fn own_task() -> u32 {
    // SAFETY: libSystem initializes this process-local Mach send-right name.
    unsafe { mach_task_self_ }
}

fn kernel_error(operation: &str, result: c_int) -> io::Error {
    io::Error::other(format!("{operation} failed with Mach status {result}"))
}

struct NameRight(u32);

impl NameRight {
    fn capture(pid: i32) -> io::Result<Option<Self>> {
        let mut name = 0;
        // SAFETY: output points to initialized storage; no task-control access
        // is requested. Kernel access checks apply to the target process.
        let result = unsafe { task_name_for_pid(own_task(), pid, &mut name) };
        if result != 0 {
            if absent_or_zombie(pid)? {
                return Ok(None);
            }
            return Err(kernel_error("task_name_for_pid", result));
        }
        if name == 0 || name == u32::MAX {
            return Err(io::Error::other("invalid acquired task-name right"));
        }
        Ok(Some(Self(name)))
    }

    fn retired(&self) -> io::Result<bool> {
        let mut kind = 0;
        // SAFETY: this object retains one name-right reference; output is valid.
        let result = unsafe { mach_port_type(own_task(), self.0, &mut kind) };
        if result != 0 {
            return Err(kernel_error("mach_port_type", result));
        }
        Ok(kind & MACH_PORT_TYPE_DEAD_NAME != 0)
    }

    fn token(&self) -> io::Result<AuditToken> {
        let mut token = AuditToken { words: [0; 8] };
        let mut count = 8;
        // SAFETY: TASK_AUDIT_TOKEN writes eight integer-sized words; count names
        // that exact writable allocation, and the name right is retained.
        let result = unsafe {
            task_info(
                self.0,
                TASK_AUDIT_TOKEN,
                token.words.as_mut_ptr().cast(),
                &mut count,
            )
        };
        if result != 0 {
            return Err(kernel_error("task_info(TASK_AUDIT_TOKEN)", result));
        }
        if count != 8 {
            return Err(io::Error::other("unexpected audit-token word count"));
        }
        Ok(token)
    }
}

impl Drop for NameRight {
    fn drop(&mut self) {
        // SAFETY: exactly one successful task_name_for_pid acquisition created
        // this owned reference. Dead-name references require deallocation too.
        let _ = unsafe { mach_port_deallocate(own_task(), self.0) };
    }
}

/// A task name right and the audit identity captured through it.
///
/// This is not a task-control right. Retirement can mean exec, not process exit.
/// Owners must rescan their session before treating retirement as closure.
pub struct RetainedProcess {
    name: NameRight,
    pid: c_int,
    token: AuditToken,
}

impl RetainedProcess {
    /// Capture a candidate; access failures remain errors. Only actual absence
    /// or a positively retired acquired right returns None.
    pub fn capture(pid: i32) -> io::Result<Option<Self>> {
        if pid <= 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid PID"));
        }
        let Some(name) = NameRight::capture(pid)? else {
            return Ok(None);
        };
        let token = match name.token() {
            Ok(token) => token,
            Err(_) if name.retired()? => return Ok(None),
            Err(error) => return Err(error),
        };
        if token.words[5] != pid as u32 {
            return Err(io::Error::other("captured task PID differs from candidate"));
        }
        let captured = Self { name, pid, token };
        if captured.retired()? {
            return Ok(None);
        }
        Ok(Some(captured))
    }

    /// Return the retained process incarnation, independently of its task port.
    pub fn identity(&self) -> [u32; 2] {
        self.token.identity()
    }

    /// Observe the numeric SID only while this captured task identity is live.
    /// A reused PID cannot authorize a signal through the retained old token.
    pub fn session(&self) -> io::Result<Option<i32>> {
        if self.retired()? {
            return Ok(None);
        }
        let session = numeric_session(self.pid)?;
        if self.retired()? {
            return Ok(None);
        }
        match session {
            Some(session) => Ok(Some(session)),
            None => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "live task identity has no observable process session",
            )),
        }
    }

    /// Whether the captured identity is positively retired. This is not proof
    /// that the process exited: exec can retire a right or advance pidversion
    /// while preserving the task-name right. The session owner must rescan.
    pub fn retired(&self) -> io::Result<bool> {
        if self.name.retired()? {
            return Ok(true);
        }
        // Crash corpses can keep a task-name right alive after proc_exit. A
        // positive absent/zombie observation settles that old identity. If the
        // PID has already been reused, obtain the current ordinary name right
        // and compare its incarnation; access failures remain errors.
        if absent_or_zombie(self.pid)? {
            return Ok(true);
        }
        let Some(current) = NameRight::capture(self.pid)? else {
            return Ok(true);
        };
        // Credential/audit-session fields may change on the same retained task;
        // only PID plus pidversion names the process incarnation. Querying the
        // fresh right also handles corpse ports that reject further task_info.
        Ok(current.token()?.identity() != self.identity())
    }

    fn signal(&self, signal: c_int) -> io::Result<()> {
        if self.retired()? {
            return Ok(());
        }
        let mut token = match self.name.token() {
            Ok(token) if token.identity() == self.identity() => token,
            // A positively changed incarnation retires the old identity. Do
            // not signal this replacement; the session owner captures it anew.
            Ok(_) => return Ok(()),
            Err(_) if self.name.retired()? => return Ok(()),
            Err(error) => return Err(error),
        };
        // SAFETY: the ABI takes a pointer to eight words. The token came from
        // the retained task, never a caller-constructed PID/version guess. The
        // kernel verifies this incarnation and ordinary signaling permission.
        let signal_with_token = signal_api()?;
        let result = unsafe { signal_with_token(&mut token, signal) };
        // This API returns an errno value directly, unlike kill(2). ESRCH only
        // says this signal found no matching incarnation; closure still waits
        // for positive retirement and a fresh complete session enumeration.
        match result {
            0 | ESRCH => Ok(()),
            error => Err(io::Error::from_raw_os_error(error)),
        }
    }

    /// Request normal terminal hangup for this retained incarnation.
    pub fn hangup(&self) -> io::Result<()> {
        self.signal(1)
    }

    /// Request termination for this retained incarnation.
    pub fn kill(&self) -> io::Result<()> {
        self.signal(9)
    }
}

fn numeric_session(pid: i32) -> io::Result<Option<i32>> {
    // SAFETY: getsid takes a value, writes no caller storage, and grants no
    // signaling authority. Callers verify a retained task after this lookup.
    let session = unsafe { getsid(pid) };
    if session >= 0 {
        return Ok(Some(session));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ESRCH) {
        Ok(None)
    } else {
        Err(error)
    }
}

fn absent_or_zombie(pid: i32) -> io::Result<bool> {
    // proc_bsdshortinfo is 64 bytes: four u32 fields, MAXCOMLEN=16 bytes,
    // then eight u32 fields. A zombie leader deliberately stays unreaped to
    // pin its SID; task-name acquisition cannot treat it as a live task.
    let mut info = [0u32; 16];
    // SAFETY: the aligned initialized allocation matches the SDK structure.
    // Flavor 13 is PROC_PIDT_SHORTBSDINFO; arg=1 includes zombies. This lookup
    // is observation only and never creates signaling authority.
    let written = unsafe {
        proc_pidinfo(
            pid,
            13,
            1,
            info.as_mut_ptr().cast(),
            size_of_val(&info) as c_int,
        )
    };
    if written == size_of_val(&info) as c_int {
        if info[0] != pid as u32 {
            return Err(io::Error::other("process status returned a different PID"));
        }
        return Ok(info[3] == 5); // SZOMB from sys/proc.h.
    }
    if written == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ESRCH) {
            return Ok(true);
        }
        return Err(error);
    }
    Err(io::Error::other("unexpected process-status result size"))
}

/// Enumerate coarse same-session candidates. The returned PIDs carry no signal
/// authority; each must be captured and its SID verified again before use.
pub fn session_candidates(session: i32) -> io::Result<Vec<i32>> {
    if session <= 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid SID"));
    }
    let mut capacity = 1024usize;
    loop {
        let mut pids = vec![0i32; capacity];
        let bytes = c_int::try_from(capacity * size_of::<i32>())
            .map_err(|_| io::Error::other("process enumeration is too large"))?;
        // SAFETY: pids is an initialized, aligned allocation of exactly bytes.
        // The API receives its capacity and returns the number of bytes written.
        let written = unsafe { proc_listpids(PROC_ALL_PIDS, 0, pids.as_mut_ptr().cast(), bytes) };
        if written <= 0 {
            // A live caller must itself be enumerable. Do not call a zero/error
            // result an empty session, even if errno was not set by libproc.
            return Err(io::Error::other("process enumeration returned no data"));
        }
        if written > bytes || !(written as usize).is_multiple_of(size_of::<i32>()) {
            return Err(io::Error::other("invalid process enumeration length"));
        }
        if written == bytes {
            if capacity == MAX_PIDS {
                return Err(io::Error::other("process enumeration remained saturated"));
            }
            capacity = (capacity * 2).min(MAX_PIDS);
            continue;
        }
        pids.truncate(written as usize / size_of::<i32>());
        let mut candidates = Vec::new();
        for pid in pids {
            if pid > 0 && numeric_session(pid)? == Some(session) {
                candidates.push(pid);
            }
        }
        return Ok(candidates);
    }
}
