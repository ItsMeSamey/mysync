//! Lookup of the fixed helper executable in the running Windows app package.
use std::{
    ffi::OsString,
    io,
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, BorrowedHandle},
    },
    path::PathBuf,
    ptr,
};
use windows_sys::{
    Win32::{
        Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS},
        Storage::Packaging::Appx::{
            GetCurrentPackageFullName, GetCurrentPackagePath, GetPackageFullName,
            GetStagedPackageOrigin, GetStagedPackagePathByFullName, PackageOrigin_DeveloperSigned,
            PackageOrigin_LineOfBusiness, PackageOrigin_Store, PackageOrigin_Unknown,
        },
        System::Threading::QueryFullProcessImageNameW,
    },
    core::PWSTR,
};

const HELPER_EXE: &str = "centeral-windows-adapter-helper.exe";
const PROVIDER_EXE: &str = "centeral.exe";
const MAX_WINDOWS_NAME: u32 = 32_768;

pub(super) fn current_package_root() -> io::Result<PathBuf> {
    let root = package_name(|len, output| {
        // SAFETY: package_name passes the required null probe or writable buffer.
        unsafe { GetCurrentPackagePath(len, output) }
    })?;
    let root = PathBuf::from(OsString::from_wide(&root));
    if !root.is_absolute() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(root)
}

pub fn installed_adapter_helper_path() -> io::Result<PathBuf> {
    Ok(verified_package_root()?.join(HELPER_EXE))
}

fn verified_package_root() -> io::Result<PathBuf> {
    let mut package = current_package_full_name()?;
    package.push(0);
    let mut origin = PackageOrigin_Unknown;
    // SAFETY: package is NUL-terminated and origin is a writable scalar.
    let code = unsafe { GetStagedPackageOrigin(package.as_ptr(), &mut origin) };
    if code != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    if ![
        PackageOrigin_Store,
        PackageOrigin_LineOfBusiness,
        PackageOrigin_DeveloperSigned,
    ]
    .contains(&origin)
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let staged = package_name(|len, output| {
        // SAFETY: package remains NUL-terminated; package_name owns the output.
        unsafe { GetStagedPackagePathByFullName(package.as_ptr(), len, output) }
    })?;
    let installed = current_package_root()?;
    if PathBuf::from(OsString::from_wide(&staged)) != installed {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(installed)
}

fn current_package_full_name() -> io::Result<Vec<u16>> {
    package_name(|len, output| {
        // SAFETY: package_name passes the required null probe or writable buffer.
        unsafe { GetCurrentPackageFullName(len, output) }
    })
}

/// Check the same original retained child handle that will be used for review
/// and pipe authentication. Neither a PID nor a caller-supplied path is authority.
pub fn verify_installed_adapter_helper(child: BorrowedHandle<'_>) -> io::Result<()> {
    verify_package_image(child, HELPER_EXE)
}

/// The elevated helper trusts only the fixed Provider image of its own package.
pub fn verify_installed_adapter_provider(provider: BorrowedHandle<'_>) -> io::Result<()> {
    verify_package_image(provider, PROVIDER_EXE)
}

pub fn verify_current_installed_adapter_provider() -> io::Result<()> {
    with_current_process(verify_installed_adapter_provider)
}

pub fn verify_current_installed_adapter_helper() -> io::Result<()> {
    with_current_process(verify_installed_adapter_helper)
}

fn with_current_process<T>(
    verify: impl FnOnce(BorrowedHandle<'_>) -> io::Result<T>,
) -> io::Result<T> {
    // SAFETY: the process pseudo-handle is valid in this process and is borrowed.
    let current = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() };
    verify(unsafe { BorrowedHandle::borrow_raw(current) })
}

fn verify_package_image(child: BorrowedHandle<'_>, fixed_image: &str) -> io::Result<()> {
    let expected = current_package_full_name()?;
    let actual = package_name(|len, output| {
        // SAFETY: the process handle remains borrowed, and package_name owns output.
        unsafe { GetPackageFullName(child.as_raw_handle(), len, output) }
    })?;
    if expected != actual {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut len = MAX_WINDOWS_NAME;
    let mut output = vec![0u16; len as usize];
    // SAFETY: the process remains borrowed and len is the exact buffer capacity.
    let ok = unsafe {
        QueryFullProcessImageNameW(child.as_raw_handle(), 0, output.as_mut_ptr(), &mut len)
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let output = output
        .get(..len as usize)
        .ok_or(io::ErrorKind::InvalidData)?;
    let actual_path = PathBuf::from(OsString::from_wide(output));
    if actual_path != verified_package_root()?.join(fixed_image) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn package_name(query: impl Fn(*mut u32, PWSTR) -> u32) -> io::Result<Vec<u16>> {
    let mut len = 0;
    let status = query(&mut len, ptr::null_mut());
    if status != ERROR_INSUFFICIENT_BUFFER {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    if !(2..=MAX_WINDOWS_NAME).contains(&len) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut output = vec![0u16; len as usize];
    let status = query(&mut len, output.as_mut_ptr());
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let [name @ .., 0] = output
        .get(..len as usize)
        .ok_or(io::ErrorKind::InvalidData)?
    else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    if name.is_empty() || name.contains(&0) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(name.to_vec())
}
