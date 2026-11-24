//! Read-only observation of the DNS configuration fields returned for one interface GUID.
use super::{Path, interface, status};
use std::{io, mem, ptr};
use windows_sys::{
    Win32::{
        Foundation::{FreeLibrary, HMODULE},
        NetworkManagement::IpHelper::{DNS_INTERFACE_SETTINGS, DNS_INTERFACE_SETTINGS_VERSION1},
        System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
    },
    core::GUID,
};

use crate::observation::{
    AdapterDnsSettingsObservation, SettingsAllocation, observation_from_settings, observe,
};

impl Path {
    /// Read the version-one DNS fields using the verified adapter's GUID.
    pub fn observe_dns_settings(self) -> io::Result<AdapterDnsSettingsObservation> {
        observe(
            self.guid,
            || {
                let row = interface(self.index)?;
                // SAFETY: Value is the integer representation of the returned interface LUID.
                if row.InterfaceIndex != self.index
                    || unsafe { row.InterfaceLuid.Value } != self.luid
                {
                    return Err(io::Error::other("original Windows interface changed"));
                }
                Ok(super::guid_value(row.InterfaceGuid))
            },
            read_settings,
        )
    }
}

type Read = unsafe extern "system" fn(GUID, *mut DNS_INTERFACE_SETTINGS) -> u32;
type Free = unsafe extern "system" fn(*mut DNS_INTERFACE_SETTINGS);
struct SystemModule(HMODULE);
impl Drop for SystemModule {
    fn drop(&mut self) {
        // SAFETY: this object owns one successful LoadLibraryExW reference.
        unsafe {
            FreeLibrary(self.0);
        }
    }
}
struct OwnedSettings {
    value: DNS_INTERFACE_SETTINGS,
    free: Free,
}
impl Drop for OwnedSettings {
    fn drop(&mut self) {
        // SAFETY: an initialized successful result is released exactly once while its DLL is loaded.
        unsafe {
            (self.free)(&mut self.value);
        }
    }
}

fn read_settings(guid: u128) -> io::Result<AdapterDnsSettingsObservation> {
    // The settings functions were added in Windows 10 build 19041. Resolve both
    // at the point of use so other UDX operations retain their existing OS support.
    // SAFETY: constant terminated DLL name, restricted to the system directory.
    let module = unsafe {
        LoadLibraryExW(
            windows_sys::w!("iphlpapi.dll"),
            ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        return Err(io::Error::last_os_error());
    }
    let module = SystemModule(module);
    // SAFETY: both symbols are resolved from this owned system module and the
    // calling conventions and signatures match the Win32 IpHelper bindings.
    let (read, free) = unsafe {
        let read = GetProcAddress(module.0, c"GetInterfaceDnsSettings".as_ptr().cast());
        let free = GetProcAddress(module.0, c"FreeInterfaceDnsSettings".as_ptr().cast());
        let (Some(read), Some(free)) = (read, free) else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Windows interface DNS settings API unavailable",
            ));
        };
        (
            mem::transmute::<unsafe extern "system" fn() -> isize, Read>(read),
            mem::transmute::<unsafe extern "system" fn() -> isize, Free>(free),
        )
    };
    // SAFETY: these symbols stay valid until module drops after the call returns.
    unsafe { read_with(guid, read, free) }
}

unsafe fn read_with(
    guid: u128,
    read: Read,
    free: Free,
) -> io::Result<AdapterDnsSettingsObservation> {
    let mut result = DNS_INTERFACE_SETTINGS {
        Version: DNS_INTERFACE_SETTINGS_VERSION1,
        ..Default::default()
    };
    // SAFETY: caller supplies the matching system function pair; only Version is set on input.
    status(unsafe { read(GUID::from_u128(guid), &mut result) })?;
    observation_from_settings(
        guid,
        OwnedSettings {
            value: result,
            free,
        },
    )
}

impl SettingsAllocation for OwnedSettings {
    fn text_fields(&self) -> [Option<&[u16]>; 4] {
        // Each pointer is optional or NUL-terminated and owned until `self` drops.
        // The borrow returned to the converter is tied to this owner.
        unsafe fn field<'a>(_owner: &'a OwnedSettings, value: *const u16) -> Option<&'a [u16]> {
            if value.is_null() {
                return None;
            }
            let mut len = 0;
            while unsafe { *value.add(len) } != 0 {
                len += 1;
            }
            Some(unsafe { std::slice::from_raw_parts(value, len) })
        }
        unsafe {
            [
                field(self, self.value.Domain),
                field(self, self.value.NameServer),
                field(self, self.value.SearchList),
                field(self, self.value.ProfileNameServer),
            ]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    thread_local! { static FREES: Cell<u32> = const { Cell::new(0) }; }
    unsafe extern "system" fn free(_: *mut DNS_INTERFACE_SETTINGS) {
        FREES.with(|n| n.set(n.get() + 1));
    }
    unsafe extern "system" fn fail(_: GUID, _: *mut DNS_INTERFACE_SETTINGS) -> u32 {
        5
    }
    unsafe extern "system" fn good(_: GUID, _: *mut DNS_INTERFACE_SETTINGS) -> u32 {
        0
    }
    unsafe extern "system" fn invalid(_: GUID, out: *mut DNS_INTERFACE_SETTINGS) -> u32 {
        static BAD: [u16; 2] = [0xd800, 0];
        unsafe {
            (*out).Domain = BAD.as_ptr().cast_mut();
        }
        0
    }
    #[test]
    fn settings_allocation_is_released_after_conversion_and_on_invalid_output() {
        FREES.with(|n| n.set(0));
        assert!(unsafe { read_with(1, fail, free) }.is_err());
        FREES.with(|n| assert_eq!(n.get(), 0));
        assert!(unsafe { read_with(1, invalid, free) }.is_err());
        let value = unsafe { read_with(1, good, free) }.unwrap();
        assert_eq!(value.interface_guid, 1);
        assert_eq!(value.name_servers, None);
        FREES.with(|n| assert_eq!(n.get(), 2));
    }
    #[test]
    fn observation_rejects_identity_loss_and_replacement() {
        assert!(
            observe(
                41,
                || Err(io::Error::other("original gone")),
                |_| panic!("unexpected settings read")
            )
            .is_err()
        );
        assert!(observe(41, || Ok(42), |_| panic!("replacement must not be queried")).is_err());
        let mut samples = [41, 42].into_iter();
        assert!(
            observe(
                41,
                || Ok(samples.next().unwrap()),
                |guid| {
                    assert_eq!(guid, 41);
                    unsafe { read_with(guid, good, free) }
                }
            )
            .is_err()
        );
    }
}
