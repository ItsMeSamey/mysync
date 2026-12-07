//! Ordinary UAC launch for the fixed installed adapter helper.
use crate::installed_helper::installed_adapter_helper_path;
use std::{
    ffi::OsStr,
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle},
        process::ExitStatusExt,
    },
    process::ExitStatus,
    ptr,
};
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize},
        Threading::{GetExitCodeProcess, WaitForSingleObject},
    },
    UI::{
        Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
        WindowsAndMessaging::SW_SHOWNORMAL,
    },
};

/// The exact handle returned by ShellExecuteExW for this process lifetime.
#[must_use = "retain the original elevated process through cleanup"]
pub struct ElevatedAdapterProcess(OwnedHandle);

impl AsHandle for ElevatedAdapterProcess {
    fn as_handle(&self) -> BorrowedHandle<'_> {
        self.0.as_handle()
    }
}

impl ElevatedAdapterProcess {
    pub fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        let process = self.0.as_raw_handle();
        // SAFETY: the exact owned process handle remains live for the call.
        match unsafe { WaitForSingleObject(process, 0) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                // SAFETY: the process handle and writable scalar remain live.
                if unsafe { GetExitCodeProcess(process, &mut code) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Some(ExitStatus::from_raw(code)))
            }
            _ => Err(io::Error::last_os_error()),
        }
    }
}

struct ShellApartment;

impl Drop for ShellApartment {
    fn drop(&mut self) {
        // SAFETY: a successful initialization was made on this same worker thread.
        unsafe { CoUninitialize() };
    }
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

/// Invoke Windows user consent from an explicit GUI action on a worker thread.
/// The argument is only the bootstrap rendezvous locator and public peer stamp.
/// Lease and handoff credentials travel on the independently verified pipe.
pub fn launch_elevated_adapter_helper(
    argument: &str,
    original_current: impl FnOnce() -> bool,
) -> io::Result<ElevatedAdapterProcess> {
    let locator = argument
        .strip_prefix("--adapter-elevated-bootstrap=")
        .or_else(|| argument.strip_prefix("--dns-recovery-elevated-bootstrap="));
    if !locator.is_some_and(|value| {
        (104..=224).contains(&value.len())
            && value.len() % 2 == 0
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    }) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let path = installed_adapter_helper_path()?;
    let directory = path.parent().ok_or(io::ErrorKind::InvalidData)?;
    let file = wide(path.as_os_str());
    let cwd = wide(directory.as_os_str());
    let verb = wide(OsStr::new("runas"));
    let parameters = wide(OsStr::new(argument));
    // SAFETY: the reserved argument is null and initialization is scoped to
    // this shell worker. Both S_OK and S_FALSE require CoUninitialize.
    let result = unsafe {
        CoInitializeEx(
            ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    if result < 0 {
        return Err(io::Error::other(
            "Windows elevation shell apartment unavailable",
        ));
    }
    let _apartment = ShellApartment;
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: verb.as_ptr(),
        lpFile: file.as_ptr(),
        lpParameters: parameters.as_ptr(),
        lpDirectory: cwd.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    if !original_current() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    // SAFETY: all strings and the complete structured input remain live through
    // the call. NOCLOSEPROCESS transfers its successful returned process handle.
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.hProcess.is_null()
        || info.hProcess == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE
    {
        return Err(io::Error::other(
            "Windows elevation returned no original process handle",
        ));
    }
    // SAFETY: the validated non-sentinel handle is owned under NOCLOSEPROCESS.
    Ok(ElevatedAdapterProcess(unsafe {
        OwnedHandle::from_raw_handle(info.hProcess)
    }))
}
