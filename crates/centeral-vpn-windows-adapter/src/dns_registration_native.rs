//! Exact native IPv4 dynamic registration boundary. Requires IP Helper 19041.
use super::{Api, CreatedAdapter, ModuleRef, local_confirmation};
use crate::dns_registration::{
    DnsRegistrationConsent, DnsRegistrationPermit, RegistrationIo, RegistrationReadback, lease_live,
};
use crate::{AdapterIdentity, Backend, LeaseBinding, Slot, State};
use centeral_sdk::vpn::ClientConfiguration;
use std::{ffi::CStr, io, ptr, time::Instant};
use windows_sys::{
    Win32::{
        Foundation::ERROR_SUCCESS,
        NetworkManagement::IpHelper::{
            DNS_INTERFACE_SETTINGS, DNS_INTERFACE_SETTINGS_VERSION1, DNS_SETTING_IPV6,
            DNS_SETTING_REGISTRATION_ENABLED,
        },
        System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
    },
    core::GUID,
};

type Get = unsafe extern "system" fn(GUID, *mut DNS_INTERFACE_SETTINGS) -> u32;
type Set = unsafe extern "system" fn(GUID, *const DNS_INTERFACE_SETTINGS) -> u32;
type Free = unsafe extern "system" fn(*mut DNS_INTERFACE_SETTINGS);

struct Exports {
    _module: ModuleRef,
    get: Get,
    set: Set,
    free: Free,
}

impl Exports {
    fn open() -> io::Result<Self> {
        let name: Vec<u16> = "iphlpapi.dll".encode_utf16().chain([0]).collect();
        // SAFETY: bounded NUL-terminated name, System32-only resolution.
        let module =
            unsafe { LoadLibraryExW(name.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if module.is_null() {
            return Err(io::Error::last_os_error());
        }
        let module = ModuleRef(module);
        let lookup = |name: &CStr| {
            // SAFETY: retained loader reference and original C string.
            unsafe { GetProcAddress(module.0, name.as_ptr().cast()) }.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "interface DNS registration exports unavailable",
                )
            })
        };
        // SAFETY: signatures exactly match the version-1 IP Helper declarations.
        let (get, set, free) = unsafe {
            (
                std::mem::transmute::<_, Get>(lookup(c"GetInterfaceDnsSettings")?),
                std::mem::transmute::<_, Set>(lookup(c"SetInterfaceDnsSettings")?),
                std::mem::transmute::<_, Free>(lookup(c"FreeInterfaceDnsSettings")?),
            )
        };
        Ok(Self {
            _module: module,
            get,
            set,
            free,
        })
    }
}

struct Readback<'a> {
    settings: DNS_INTERFACE_SETTINGS,
    exports: &'a Exports,
}

impl Drop for Readback<'_> {
    fn drop(&mut self) {
        // SAFETY: this successful response owns exactly its original allocation
        // set. The corresponding IP Helper module stays loaded until after free.
        unsafe { (self.exports.free)(&mut self.settings) };
    }
}

struct OriginalDns<'a> {
    api: &'a Api,
    handle: &'a CreatedAdapter,
    exports: Exports,
}

fn native_guid(adapter: AdapterIdentity) -> GUID {
    let bytes = adapter.guid;
    GUID {
        data1: u32::from_be_bytes(bytes[..4].try_into().expect("fixed GUID field")),
        data2: u16::from_be_bytes(bytes[4..6].try_into().expect("fixed GUID field")),
        data3: u16::from_be_bytes(bytes[6..8].try_into().expect("fixed GUID field")),
        data4: bytes[8..].try_into().expect("fixed GUID field"),
    }
}

fn status(code: u32) -> io::Result<()> {
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

impl RegistrationIo for OriginalDns<'_> {
    fn identity(&self) -> Option<AdapterIdentity> {
        self.api.identity(self.handle)
    }

    fn read_registration(&self, adapter: AdapterIdentity) -> io::Result<RegistrationReadback> {
        let mut settings = DNS_INTERFACE_SETTINGS {
            Version: DNS_INTERFACE_SETTINGS_VERSION1,
            ..Default::default()
        };
        // Microsoft requires Flags=0 on input. This readback proves IPv4 only.
        // SAFETY: exact retained GUID and writable version-1 object.
        status(unsafe { (self.exports.get)(native_guid(adapter), &mut settings) })?;
        let readback = Readback {
            settings,
            exports: &self.exports,
        };
        let settings = &readback.settings;
        if settings.Version != DNS_INTERFACE_SETTINGS_VERSION1
            || settings.Flags & u64::from(DNS_SETTING_IPV6) != 0
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        match settings.RegistrationEnabled {
            // Explicit verification is required to make source addresses selectable.
            0 if settings.Flags & u64::from(DNS_SETTING_REGISTRATION_ENABLED) != 0 => {
                Ok(RegistrationReadback::Disabled)
            }
            0 => Ok(RegistrationReadback::Unspecified),
            1 => Ok(RegistrationReadback::Enabled),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    fn suppress_registration(&self, adapter: AdapterIdentity) -> io::Result<()> {
        let settings = DNS_INTERFACE_SETTINGS {
            Version: DNS_INTERFACE_SETTINGS_VERSION1,
            Flags: u64::from(DNS_SETTING_REGISTRATION_ENABLED),
            RegistrationEnabled: 0,
            ..Default::default()
        };
        // SAFETY: one documented flag, all other fields zero, and exact GUID.
        status(unsafe { (self.exports.set)(native_guid(adapter), &settings) })
    }
}

impl DnsRegistrationConsent {
    pub fn ask_interactively(
        binding: &LeaseBinding,
        adapter: AdapterIdentity,
        configuration: &ClientConfiguration,
        deadline: Instant,
        original_current: impl Fn() -> bool,
    ) -> io::Result<Option<Self>> {
        if configuration.network.ipv6.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "independent IPv6 registration readback unavailable",
            ));
        }
        if !original_current() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let consent =
            Self::from_confirmed_activation(binding.clone(), adapter, configuration, deadline)
                .ok_or(io::ErrorKind::InvalidInput)?;
        let text = format!(
            "Disable dynamic DNS registration on this new Centeral adapter before its negotiated IPv4 address becomes selectable?\r\n\r\nAddress  {}\r\nAdapter  {:02x?}\r\n\r\nThis applies until Centeral removes this adapter. DNS servers and suffixes are unchanged.",
            configuration.network.ipv4, adapter.guid
        );
        let confirmed = local_confirmation("Centeral interface DNS registration", &text)?;
        if Instant::now() >= deadline || !lease_live(consent.expires_at) || !original_current() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(confirmed.then_some(consent))
    }
}

impl Slot<Api> {
    pub(super) fn suppress_dns_registration(
        &mut self,
        binding: &LeaseBinding,
        consent: &DnsRegistrationConsent,
        original_current: impl Fn() -> bool,
    ) -> io::Result<DnsRegistrationPermit> {
        if binding != &self.binding
            || binding != &consent.binding
            || self.published != Some(consent.adapter)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let current = || {
            Instant::now() < consent.deadline
                && lease_live(consent.expires_at)
                && !self.packets.original_admission_stopped()
                && original_current()
                && !self.packets.original_admission_stopped()
                && Instant::now() < consent.deadline
                && lease_live(consent.expires_at)
        };
        if !current() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let State::Owned(handle) = &self.state else {
            return Err(io::ErrorKind::PermissionDenied.into());
        };
        let io = OriginalDns {
            api: &self.backend,
            handle,
            exports: Exports::open()?,
        };
        self.dns_registration
            .prepare(&io, consent.adapter, &current)?;
        Ok(DnsRegistrationPermit {
            binding: binding.clone(),
            adapter: consent.adapter,
            deadline: consent.deadline,
            expires_at: consent.expires_at,
        })
    }

    pub(super) fn dns_registration_current(
        &self,
        permit: &DnsRegistrationPermit,
        binding: &LeaseBinding,
        configuration: &ClientConfiguration,
        original_current: &impl Fn() -> bool,
    ) -> io::Result<()> {
        if binding != &self.binding
            || binding != &permit.binding
            || self.published != Some(permit.adapter)
            || configuration.network.ipv6.is_some()
            || configuration.digest().ok().as_ref() != Some(&binding.config_digest)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let current = || {
            Instant::now() < permit.deadline
                && lease_live(permit.expires_at)
                && !self.packets.original_admission_stopped()
                && original_current()
                && !self.packets.original_admission_stopped()
                && Instant::now() < permit.deadline
                && lease_live(permit.expires_at)
        };
        if !current() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let State::Owned(handle) = &self.state else {
            return Err(io::ErrorKind::PermissionDenied.into());
        };
        let io = OriginalDns {
            api: &self.backend,
            handle,
            exports: Exports::open()?,
        };
        self.dns_registration.verify(&io, permit.adapter, &current)
    }
}

impl super::AdapterOwner {
    /// Retire source-address preparation and its per-interface registration
    /// state through the original adapter. This has no route-absence authority.
    pub fn retire_source_preparation(binding: &LeaseBinding) -> crate::SourcePreparationRetirement {
        use crate::{PacketStop, SourcePreparationRetirement};
        if !binding.is_valid() {
            return SourcePreparationRetirement::ForeignBinding;
        }
        match Self::stop_packets_for_original(binding) {
            PacketStop::Closed => {}
            PacketStop::ForeignSession => return SourcePreparationRetirement::ForeignBinding,
            PacketStop::CleanupPending => return SourcePreparationRetirement::Pending,
        }
        let mut parked = super::original();
        if super::FORWARDING_ENTERED.get() == Some(binding) {
            return SourcePreparationRetirement::Pending;
        }
        match parked.exact(binding) {
            Some(slot) => slot.retire_source_preparation(binding),
            None => SourcePreparationRetirement::ForeignBinding,
        }
    }
}
