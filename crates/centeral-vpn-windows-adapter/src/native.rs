// Wintun 0.14.1 API: https://git.zx2c4.com/wintun/tree/api/wintun.h?h=0.14.1
use super::*;
#[path = "activation_native.rs"]
mod activation_native;
pub use activation_native::{
    Ipv4ActivationCleanup, Ipv4DefaultConsent, Ipv4DefaultObservation, ask_ipv4_dns_policy,
    ask_ipv4_dns_recovery,
};
#[path = "address_native.rs"]
mod address_native;
#[path = "dns_registration_native.rs"]
mod dns_registration_native;
#[path = "route_native.rs"]
mod route_native;
use crate::packet::{OriginalAdmission, PacketRing, SessionKey, receive_ring, send_ring};
use centeral_sdk::vpn::ClientConfiguration;
use std::{
    ffi::{CStr, c_void},
    fmt::Write,
    io,
    os::windows::ffi::OsStrExt,
    ptr::{self, NonNull},
    sync::{Mutex, MutexGuard},
};
use windows_sys::{
    Win32::{
        Foundation::{
            ERROR_BUFFER_OVERFLOW, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, FreeLibrary, HANDLE,
            HMODULE, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        NetworkManagement::{
            IpHelper::{FreeMibTable, GetIfEntry2, GetIfTable2, MIB_IF_ROW2, MIB_IF_TABLE2},
            Ndis::NET_LUID_LH,
        },
        System::{
            LibraryLoader::{
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN,
                GetModuleHandleExW, GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
                LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
            },
            Threading::WaitForSingleObject,
        },
    },
    core::{GUID, PCWSTR},
};

type Create = unsafe extern "system" fn(PCWSTR, PCWSTR, *const GUID) -> *mut c_void;
type Close = unsafe extern "system" fn(*mut c_void);
type StartSession = unsafe extern "system" fn(*mut c_void, u32) -> *mut c_void;
type EndSession = unsafe extern "system" fn(*mut c_void);
type ReadWaitEvent = unsafe extern "system" fn(*mut c_void) -> HANDLE;
type ReceivePacket = unsafe extern "system" fn(*mut c_void, *mut u32) -> *mut u8;
type ReleasePacket = unsafe extern "system" fn(*mut c_void, *const u8);
type AllocatePacket = unsafe extern "system" fn(*mut c_void, u32) -> *mut u8;
type SendPacket = unsafe extern "system" fn(*mut c_void, *const u8);
type InterfaceLuid = unsafe extern "system" fn(*mut c_void, *mut NET_LUID_LH);

struct ModuleRef(HMODULE);

impl Drop for ModuleRef {
    fn drop(&mut self) {
        // SAFETY: ModuleRef owns exactly one loader reference.
        unsafe { FreeLibrary(self.0) };
    }
}

#[derive(Clone, Copy)]
struct Api {
    create: Create,
    close: Close,
    luid: InterfaceLuid,
    start_session: StartSession,
    end_session: EndSession,
    read_wait_event: ReadWaitEvent,
    receive_packet: ReceivePacket,
    release_packet: ReleasePacket,
    allocate_packet: AllocatePacket,
    send_packet: SendPacket,
}

/// Installed Wintun API, bound to the sole original helper operation.
pub struct InstalledWintun(LeaseBinding);

#[derive(Debug)]
pub enum WintunLoadError {
    NotStarted(io::Error),
    OriginalRetained(AdapterRetention),
    /// The loader may have entered Wintun's vendor initialization, which can
    /// change legacy devices. This original operation still has cleanup debt.
    InitializationUncertain(io::Error),
}

static ORIGINAL: Mutex<Parking<Api>> = Mutex::new(Parking::Empty);
static PACKET_ADMISSION: OriginalAdmission = OriginalAdmission::new();
// Set only under the original native owner lock. This is sticky even when
// packet ACK, pipe or process-side setup tracking is lost.
static FORWARDING_ENTERED: std::sync::OnceLock<LeaseBinding> = std::sync::OnceLock::new();

fn original() -> MutexGuard<'static, Parking<Api>> {
    ORIGINAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Before an installer invokes its vetted module loader, acquire this guard.
/// A failed load or a dropped guard retains initialization uncertainty.
#[must_use = "retain and complete the original Wintun initialization attempt"]
pub struct WintunInitialization(LeaseBinding);

impl WintunInitialization {
    pub fn begin(
        binding: &LeaseBinding,
        consent: &ProvisioningConsent,
        original_current: impl Fn() -> bool,
    ) -> Result<Self, WintunLoadError> {
        check_approval(binding, consent, &original_current)
            .map_err(|error| load_not_started(binding, error))?;
        let mut parked = original();
        parked
            .begin(binding)
            .map_err(WintunLoadError::OriginalRetained)?;
        PACKET_ADMISSION.bind(binding.clone());
        Ok(Self(binding.clone()))
    }

    /// Transfers the verified module reference to the original helper.
    ///
    /// # Safety
    /// `module` must be a valid owned loader reference for the approved,
    /// architecture-matched Wintun 0.14.1 ABI. The installer must enforce file
    /// provenance and dependency lookup before executing its loader, and hold
    /// this exact guard across the executing call. Transfer is unconditional.
    pub unsafe fn adopt_verified_module(
        self,
        module: HMODULE,
    ) -> Result<InstalledWintun, WintunLoadError> {
        if module.is_null() {
            return Err(WintunLoadError::InitializationUncertain(
                io::ErrorKind::InvalidInput.into(),
            ));
        }
        // SAFETY: the caller transfers a verified module's owned ref.
        let api = unsafe { resolve(ModuleRef(module)) }
            .map_err(WintunLoadError::InitializationUncertain)?;
        let gate = PACKET_ADMISSION
            .lookup(&self.0)
            .ok()
            .flatten()
            .ok_or_else(|| {
                WintunLoadError::InitializationUncertain(io::ErrorKind::InvalidData.into())
            })?;
        let mut state = original();
        if !state.park(&self.0, api) {
            return Err(WintunLoadError::InitializationUncertain(
                io::ErrorKind::AlreadyExists.into(),
            ));
        }
        state
            .exact(&self.0)
            .expect("exact parked Wintun API")
            .packets
            .use_original_admission(gate);
        Ok(InstalledWintun(self.0.clone()))
    }
}

impl Drop for WintunInitialization {
    fn drop(&mut self) {
        original().fail(&self.0);
    }
}

impl InstalledWintun {
    /// Load the fixed library from the current helper's trusted package root.
    /// An unpackaged installer may supply its independently vetted module using
    /// WintunInitialization. Wintun can clean legacy devices during DLL load.
    pub fn load_current_package(
        binding: &LeaseBinding,
        consent: &ProvisioningConsent,
        original_current: impl Fn() -> bool,
    ) -> Result<Self, WintunLoadError> {
        check_approval(binding, consent, &original_current)
            .map_err(|error| load_not_started(binding, error))?;
        let wide = package_dll_path().map_err(|error| load_not_started(binding, error))?;
        let attempt = WintunInitialization::begin(binding, consent, original_current)?;
        // SAFETY: NUL-terminated fixed absolute package path and restricted
        // dependency search through that directory and System32.
        let module = unsafe {
            LoadLibraryExW(
                wide.as_ptr(),
                ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return Err(WintunLoadError::InitializationUncertain(
                io::Error::last_os_error(),
            ));
        }
        // SAFETY: the executing call used the fixed trusted package path and
        // returned an owned reference to the original Wintun module.
        unsafe { attempt.adopt_verified_module(module) }
    }

    /// The exact slot is already parked outside this capability's lifetime.
    pub fn into_owner(self) -> AdapterOwner {
        AdapterOwner(self.0)
    }
}

fn load_not_started(binding: &LeaseBinding, error: io::Error) -> WintunLoadError {
    match original().retention(binding) {
        AdapterRetention::NoOperation => WintunLoadError::NotStarted(error),
        retained => WintunLoadError::OriginalRetained(retained),
    }
}

fn package_dll_path() -> io::Result<Vec<u16>> {
    Ok(crate::installed_helper::current_package_root()?
        .join("wintun.dll")
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect())
}

unsafe fn resolve(module: ModuleRef) -> io::Result<Api> {
    let get = |name: &CStr| {
        // SAFETY: the owned module reference and C export string remain valid.
        unsafe { GetProcAddress(module.0, name.as_ptr().cast()) }
            .ok_or_else(io::Error::last_os_error)
    };
    // SAFETY: each named export is cast to its exact system ABI signature
    // declared in the approved Wintun header. None is called before pinning.
    let api = unsafe {
        Api {
            create: std::mem::transmute::<_, Create>(get(c"WintunCreateAdapter")?),
            close: std::mem::transmute::<_, Close>(get(c"WintunCloseAdapter")?),
            luid: std::mem::transmute::<_, InterfaceLuid>(get(c"WintunGetAdapterLUID")?),
            start_session: std::mem::transmute::<_, StartSession>(get(c"WintunStartSession")?),
            end_session: std::mem::transmute::<_, EndSession>(get(c"WintunEndSession")?),
            read_wait_event: std::mem::transmute::<_, ReadWaitEvent>(get(
                c"WintunGetReadWaitEvent",
            )?),
            receive_packet: std::mem::transmute::<_, ReceivePacket>(get(c"WintunReceivePacket")?),
            release_packet: std::mem::transmute::<_, ReleasePacket>(get(
                c"WintunReleaseReceivePacket",
            )?),
            allocate_packet: std::mem::transmute::<_, AllocatePacket>(get(
                c"WintunAllocateSendPacket",
            )?),
            send_packet: std::mem::transmute::<_, SendPacket>(get(c"WintunSendPacket")?),
        }
    };
    let mut pinned = ptr::null_mut();
    // SAFETY: FROM_ADDRESS interprets lpModuleName as a mapped image address.
    // The owned original module base stays mapped through pin acquisition.
    if unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
            module.0.cast(),
            &mut pinned,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if pinned != module.0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(api)
}

fn check_approval(
    binding: &LeaseBinding,
    consent: &ProvisioningConsent,
    original_current: &impl Fn() -> bool,
) -> io::Result<()> {
    if binding != &consent.binding || Instant::now() >= consent.deadline || !original_current() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

/// Capability naming the exact adapter slot parked in this helper process.
#[must_use = "the original adapter must be reconciled before helper exit"]
pub struct AdapterOwner(LeaseBinding);

impl AdapterOwner {
    /// Retire the original adapter/address setup, which has no default route
    /// writer. A forwarding transaction cannot use this setup-only receipt as
    /// evidence of withdrawing its routes or draining its other consumers.
    pub fn retire_adapter_setup(binding: &LeaseBinding) -> SetupRetirement {
        if !binding.is_valid() {
            return SetupRetirement::ForeignBinding;
        }
        match Self::stop_packets_for_original(binding) {
            PacketStop::Closed => {
                let mut parked = original();
                if FORWARDING_ENTERED.get() == Some(binding) {
                    return SetupRetirement::Pending;
                }
                parked.retire_adapter_setup(binding)
            }
            PacketStop::ForeignSession => SetupRetirement::ForeignBinding,
            PacketStop::CleanupPending => SetupRetirement::Pending,
        }
    }

    /// Called after exact local forwarding consent and original authenticated
    /// Start, before an ACK that could admit the first packet.
    pub fn mark_forwarding_entered(
        binding: &LeaseBinding,
        adapter: AdapterIdentity,
    ) -> io::Result<()> {
        let mut parked = original();
        let slot = parked
            .exact(binding)
            .ok_or(io::ErrorKind::PermissionDenied)?;
        let admission = PACKET_ADMISSION
            .lookup(binding)
            .map_err(|_| io::ErrorKind::PermissionDenied)?
            .ok_or(io::ErrorKind::PermissionDenied)?;
        if slot.published != Some(adapter) || admission.stopped() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        FORWARDING_ENTERED
            .set(binding.clone())
            .map_err(|_| io::Error::from(io::ErrorKind::AlreadyExists))
    }

    /// Use in the helper shutdown barrier, including after a command was cancelled.
    /// Initializing and InitializationUncertain are debt, not clean shutdown.
    pub fn retention(binding: &LeaseBinding) -> AdapterRetention {
        original().retention(binding)
    }

    /// Recovers only the existing parked original in this helper process.
    pub fn resume(binding: &LeaseBinding) -> Option<Self> {
        original().exact(binding).map(|_| Self(binding.clone()))
    }

    /// Retrieve the exact identity from a completed provision whose reply may
    /// have been lost. No route or adapter provisioning is performed here.
    pub fn published_identity(&self) -> Option<AdapterIdentity> {
        original().exact(&self.0).and_then(|slot| slot.published)
    }

    /// Shutdown through the original retained state, even after initialization
    /// failed or its caller was cancelled. A pre-load stop seals against a later
    /// load. This entry point preserves uncertain initialization as cleanup debt.
    pub fn release_original(cleared: &RoutesCleared) -> ReleaseState {
        let mut parked = original();
        if FORWARDING_ENTERED.get() == Some(&cleared.binding) {
            return ReleaseState::CleanupPending;
        }
        parked.release_original(cleared)
    }

    /// Synchronized access to the parked create handle. `original_current` may
    /// read the observed attachment but must not reenter this adapter owner.
    pub fn provision(
        &mut self,
        binding: &LeaseBinding,
        consent: &ProvisioningConsent,
        original_current: impl Fn() -> bool,
    ) -> Result<AdapterIdentity, ProvisionError> {
        original()
            .exact(&self.0)
            .ok_or(ProvisionError::ForeignBinding)?
            .provision(binding, consent, original_current)
    }

    /// Create the exact negotiated addresses on the original adapter.
    /// The liveness check is synchronous and must not reenter this owner.
    /// Preferred is an address readback result only.
    pub fn prepare_addresses(
        &mut self,
        binding: &LeaseBinding,
        configuration: &ClientConfiguration,
        consent: &AddressConsent,
        original_current: impl Fn() -> bool,
    ) -> Result<AddressPreparation, AddressError> {
        if binding != &self.0 {
            return Err(AddressError::ForeignBinding);
        }
        let admission = PACKET_ADMISSION
            .lookup(&self.0)
            .map_err(|_| AddressError::ForeignBinding)?
            .ok_or(AddressError::AdapterUnavailable)?;
        if admission.stopped() {
            return Err(AddressError::Revoked);
        }
        original()
            .exact(binding)
            .ok_or(AddressError::ForeignBinding)?
            .prepare_addresses(binding, configuration, consent, original_current)
    }

    /// Create source-eligible IPv4 only after original-adapter registration
    /// suppression is verified. The local decision covers these two effects.
    /// A future transaction owns both stages through exact adapter retirement.
    /// The synchronous liveness callback must not reenter the adapter owner.
    pub fn prepare_source_addresses(
        &mut self,
        binding: &LeaseBinding,
        configuration: &ClientConfiguration,
        consent: &ActivationConsent,
        original_current: impl Fn() -> bool,
    ) -> Result<AddressPreparation, AddressError> {
        if binding != &self.0 {
            return Err(AddressError::ForeignBinding);
        }
        let admission = PACKET_ADMISSION
            .lookup(binding)
            .map_err(|_| AddressError::ForeignBinding)?
            .ok_or(AddressError::AdapterUnavailable)?;
        let current = || !admission.stopped() && original_current();
        if !current() {
            return Err(AddressError::Revoked);
        }
        let (adapter, deadline) = consent.scope();
        let registration = DnsRegistrationConsent::from_confirmed_activation(
            binding.clone(),
            adapter,
            configuration,
            deadline,
        )
        .ok_or(AddressError::Revoked)?;
        let mut parked = original();
        let slot = parked.exact(binding).ok_or(AddressError::ForeignBinding)?;
        slot.check_source_address_scope(binding, configuration, consent)?;
        let permit = slot
            .suppress_dns_registration(binding, &registration, &current)
            .map_err(AddressError::Registration)?;
        slot.prepare_source_addresses(binding, configuration, consent, |slot| {
            slot.dns_registration_current(&permit, binding, configuration, &current)
                .is_ok()
        })
    }

    /// Explicit packet-only setup for the exact authenticated configuration.
    /// The callback samples external original authority outside the owner lock.
    /// Forwarding also requires the platform's independent route exclusion.
    pub fn start_packet_session(
        &mut self,
        adapter: AdapterIdentity,
        configuration: ClientConfiguration,
        deadline: Instant,
        original_current: impl Fn() -> bool,
    ) -> Result<PacketSession, PacketError> {
        if !original_current() {
            return Err(PacketError::Revoked);
        }
        let admission = PACKET_ADMISSION
            .lookup(&self.0)
            .map_err(|_| PacketError::ForeignSession)?
            .ok_or(PacketError::AdapterUnavailable)?;
        if admission.stopped() {
            return Err(PacketError::Stopped);
        }
        let session = {
            original()
                .exact(&self.0)
                .ok_or(PacketError::ForeignSession)?
                .start_packets(adapter, configuration, deadline, || true)
                .map(PacketSession)?
        };
        if !original_current() {
            return match session.stop() {
                PacketStop::Closed => Err(PacketError::Revoked),
                _ => Err(PacketError::CleanupPending),
            };
        }
        session.0.check_admission()?;
        Ok(session)
    }

    /// Seal the original operation before contending on its packet owner lock.
    /// A missing, not-yet-started or ended packet session is already closed.
    pub fn stop_packets_for_original(binding: &LeaseBinding) -> PacketStop {
        match PACKET_ADMISSION.seal(binding) {
            Ok(true) => {}
            Ok(false) => return PacketStop::Closed,
            Err(error) => return error,
        }
        let mut state = original();
        if let Some(slot) = state.exact(binding) {
            return slot.stop_original_packets();
        }
        match state.retention(binding) {
            AdapterRetention::Initializing
            | AdapterRetention::InitializationUncertain
            | AdapterRetention::NoOperation
            | AdapterRetention::Closed => PacketStop::Closed,
            _ => PacketStop::ForeignSession,
        }
    }

    pub fn stop_original_packet_session(&mut self) -> PacketStop {
        Self::stop_packets_for_original(&self.0)
    }

    pub fn release(&mut self, cleared: &RoutesCleared) -> ReleaseState {
        let mut parked = original();
        if FORWARDING_ENTERED.get() == Some(&self.0) {
            return ReleaseState::CleanupPending;
        }
        parked
            .exact(&self.0)
            .map_or(ReleaseState::ForeignBinding, |slot| slot.release(cleared))
    }
}

/// Opaque identity of one generation of the registered Wintun packet session.
/// Dropping it does not release ownership. The original adapter retains it.
/// The external liveness callback is an additional observation outside the
/// owner lock. Authoritative revocation must seal original or session admission.
/// Stop closes that sticky gate, then joins already admitted native work before
/// calling WintunEndSession. A true callback does not establish route authority.
#[must_use = "stop the original packet session before adapter release"]
pub struct PacketSession(SessionKey);

impl PacketSession {
    pub fn try_receive(
        &self,
        output: &mut [u8],
        original_current: impl Fn() -> bool,
    ) -> Result<PacketReceive, PacketError> {
        self.0.check_admission()?;
        if !original_current() {
            return Err(PacketError::Revoked);
        }
        let result = {
            original()
                .exact(&self.0.binding)
                .ok_or(PacketError::ForeignSession)?
                .receive_packet(&self.0, output, || true)?
        };
        if let PacketReceive::Packet(size) = result {
            if !original_current() || self.0.check_admission().is_err() {
                output[..size].fill(0);
                return Err(PacketError::Revoked);
            }
        }
        Ok(result)
    }

    pub fn try_send(
        &self,
        bytes: &[u8],
        original_current: impl Fn() -> bool,
    ) -> Result<PacketSend, PacketError> {
        self.0.check_admission()?;
        if !original_current() {
            return Err(PacketError::Revoked);
        }
        original()
            .exact(&self.0.binding)
            .ok_or(PacketError::ForeignSession)?
            .send_packet(&self.0, bytes, || true)
    }

    /// One bounded native wait. The event is borrowed only under the owner
    /// lock and is never exported or closed. After Readable, retry receive.
    pub fn wait_readable(
        &self,
        budget: Duration,
        original_current: impl Fn() -> bool,
    ) -> Result<PacketReadiness, PacketError> {
        self.0.check_admission()?;
        if !original_current() {
            return Err(PacketError::Revoked);
        }
        let readiness = {
            original()
                .exact(&self.0.binding)
                .ok_or(PacketError::ForeignSession)?
                .wait_readable(&self.0, budget, || true)?
        };
        if !original_current() {
            return Err(PacketError::Revoked);
        }
        self.0.check_admission()?;
        Ok(readiness)
    }

    /// Close admission for this generation before waiting for an in-flight
    /// packet/short event wait to release the original owner lock.
    pub fn stop(&self) -> PacketStop {
        self.0.mark_stopped();
        original()
            .exact(&self.0.binding)
            .map_or(PacketStop::ForeignSession, |slot| {
                slot.stop_packets(&self.0)
            })
    }
}

struct NativeSession(NonNull<c_void>);

// SAFETY: Wintun sessions allow packet operations from multiple threads. All
// access and the single EndSession are additionally serialized by ORIGINAL.
unsafe impl Send for NativeSession {}

struct NativeRing<'a> {
    api: &'a Api,
    session: &'a NativeSession,
}

// SAFETY: this ring borrows the exact session protected by ORIGINAL. Wintun
// transfers one grant per non-null pointer and the terminal calls consume it.
unsafe impl PacketRing for NativeRing<'_> {
    fn receive(&self) -> io::Result<Option<(NonNull<u8>, usize)>> {
        let mut size = 0;
        // SAFETY: native session is live and size is writable for the call.
        let packet = unsafe { (self.api.receive_packet)(self.session.0.as_ptr(), &mut size) };
        if let Some(packet) = NonNull::new(packet) {
            return Ok(Some((packet, size as usize)));
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_NO_MORE_ITEMS as i32) {
            Ok(None)
        } else {
            Err(error)
        }
    }

    unsafe fn release(&self, packet: NonNull<u8>) {
        // SAFETY: PacketRing caller transfers its unique original receive grant.
        unsafe { (self.api.release_packet)(self.session.0.as_ptr(), packet.as_ptr()) };
    }

    fn allocate(&self, length: u32) -> io::Result<Option<NonNull<u8>>> {
        // SAFETY: caller checked packet length and the exact native session is live.
        let packet = unsafe { (self.api.allocate_packet)(self.session.0.as_ptr(), length) };
        if let Some(packet) = NonNull::new(packet) {
            return Ok(Some(packet));
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_BUFFER_OVERFLOW as i32) {
            Ok(None)
        } else {
            Err(error)
        }
    }

    unsafe fn send(&self, packet: NonNull<u8>) {
        // SAFETY: PacketRing caller transfers its unique initialized send grant.
        unsafe { (self.api.send_packet)(self.session.0.as_ptr(), packet.as_ptr()) };
    }
}

// The parked slot consumes this only during explicit original release.
struct CreatedAdapter(NonNull<c_void>);

// SAFETY: the Wintun adapter is a process-local opaque resource, with no thread
// affinity in its API. The helper's static mutex serializes all access to it,
// including the single close, and no foreign thread can borrow a raw handle.
unsafe impl Send for CreatedAdapter {}

fn guid_bytes(guid: &GUID) -> [u8; 16] {
    let mut result = [0; 16];
    result[..4].copy_from_slice(&guid.data1.to_be_bytes());
    result[4..6].copy_from_slice(&guid.data2.to_be_bytes());
    result[6..8].copy_from_slice(&guid.data3.to_be_bytes());
    result[8..].copy_from_slice(&guid.data4);
    result
}

struct Interfaces(*mut MIB_IF_TABLE2);

impl Drop for Interfaces {
    fn drop(&mut self) {
        // SAFETY: owns one table obtained on success from GetIfTable2.
        unsafe { FreeMibTable(self.0.cast()) };
    }
}

impl Backend for Api {
    type Handle = CreatedAdapter;
    type Session = NativeSession;

    fn start_session(&self, adapter: &Self::Handle, capacity: u32) -> io::Result<NativeSession> {
        // SAFETY: exact adapter is still owned and capacity is the supported
        // fixed power-of-two size. A non-null return goes to the original slot.
        let session = unsafe { (self.start_session)(adapter.0.as_ptr(), capacity) };
        NonNull::new(session)
            .map(NativeSession)
            .ok_or_else(io::Error::last_os_error)
    }

    fn end_session(&self, session: NativeSession) {
        // SAFETY: this consumes the exact original session under the same lock
        // that protects all packet grants and the borrowed read event.
        unsafe { (self.end_session)(session.0.as_ptr()) };
    }

    fn receive_packet(
        &self,
        session: &NativeSession,
        output: &mut [u8],
    ) -> io::Result<PacketReceive> {
        receive_ring(&NativeRing { api: self, session }, output)
    }

    fn send_packet(&self, session: &NativeSession, bytes: &[u8]) -> io::Result<PacketSend> {
        send_ring(&NativeRing { api: self, session }, bytes)
    }

    fn wait_readable(
        &self,
        session: &NativeSession,
        timeout: Duration,
    ) -> io::Result<PacketReadiness> {
        // SAFETY: the exact session owns this event. The owner lock keeps it
        // valid through the bounded wait; this code never closes its handle.
        let event = unsafe { (self.read_wait_event)(session.0.as_ptr()) };
        if event.is_null() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // SAFETY: the session-owned event remains borrowed through this wait.
        match unsafe { WaitForSingleObject(event, timeout.as_millis() as u32) } {
            WAIT_OBJECT_0 => Ok(PacketReadiness::Readable),
            WAIT_TIMEOUT => Ok(PacketReadiness::Timeout),
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn create(&self) -> Result<Self::Handle, CreateFailure> {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|_| CreateFailure::NotStarted)?;
        let mut name = String::from("Centeral-");
        for byte in random {
            write!(name, "{byte:02x}").expect("writing to String cannot fail");
        }
        let name: Vec<_> = name.encode_utf16().chain(Some(0)).collect();
        let tunnel: Vec<_> = "Centeral".encode_utf16().chain(Some(0)).collect();
        // SAFETY: names are bounded, NUL-terminated wide strings. A null GUID
        // delegates new interface identity to Windows. Only the owned Create
        // result enters the slot, with no by-name lookup path.
        NonNull::new(unsafe { (self.create)(name.as_ptr(), tunnel.as_ptr(), ptr::null()) })
            .map(CreatedAdapter)
            .ok_or(CreateFailure::UnknownEffects)
    }

    fn identity(&self, handle: &Self::Handle) -> Option<AdapterIdentity> {
        let mut luid = NET_LUID_LH { Value: 0 };
        // SAFETY: the live original adapter is serialized by the owner lock;
        // the writable NET_LUID survives for the entire call.
        unsafe { (self.luid)(handle.0.as_ptr(), &mut luid) };
        // SAFETY: Value is the u64 representation of the initialized NET_LUID.
        let original = NonZeroU64::new(unsafe { luid.Value })?;
        let mut row = MIB_IF_ROW2 {
            InterfaceLuid: luid,
            ..Default::default()
        };
        // SAFETY: initialized writable row keyed by the sampled live handle LUID.
        if unsafe { GetIfEntry2(&mut row) } != ERROR_SUCCESS
            // SAFETY: a successful call initialized the returned LUID union.
            || unsafe { row.InterfaceLuid.Value } != original.get()
        {
            return None;
        }
        let guid = guid_bytes(&row.InterfaceGuid);
        (guid != [0; 16]).then_some(AdapterIdentity {
            luid: original,
            guid,
        })
    }

    fn all_interfaces_absent(&self, observed: &[Option<AdapterIdentity>]) -> bool {
        let mut table = ptr::null_mut();
        // SAFETY: passes a writable pointer for the IP Helper-owned table.
        if unsafe { GetIfTable2(&mut table) } != ERROR_SUCCESS || table.is_null() {
            return false;
        }
        let table = Interfaces(table);
        // SAFETY: GetIfTable2 returned populated header and row storage. The
        // windows-sys C layout handles padding before the first and between rows.
        let count = unsafe { (*table.0).NumEntries } as usize;
        if count > (isize::MAX as usize) / std::mem::size_of::<MIB_IF_ROW2>() {
            return false;
        }
        let first = unsafe { ptr::addr_of!((*table.0).Table) }.cast::<MIB_IF_ROW2>();
        for ordinal in 0..count {
            // SAFETY: the IP Helper table allocation contains count rows, each
            // aligned and valid until Interfaces drops the original allocation.
            let row = unsafe { &*first.add(ordinal) };
            let guid = guid_bytes(&row.InterfaceGuid);
            // SAFETY: Value is the u64 view of the populated OS InterfaceLuid.
            let luid = unsafe { row.InterfaceLuid.Value };
            if observed
                .iter()
                .flatten()
                .any(|entry| entry.guid == guid || entry.luid.get() == luid)
            {
                return false;
            }
        }
        true
    }

    fn close(&self, handle: Self::Handle) {
        // SAFETY: consumes exactly one original handle returned by Create. The
        // owner already checked the confirmed cleanup receipt for this operation.
        unsafe { (self.close)(handle.0.as_ptr()) };
    }
}

fn local_confirmation(title: &str, message: &str) -> io::Result<bool> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IDYES, MB_DEFBUTTON2, MB_ICONINFORMATION, MB_YESNOCANCEL, MessageBoxW,
    };
    let message: Vec<u16> = message.encode_utf16().chain(Some(0)).collect();
    let title: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
    // SAFETY: both NUL-terminated buffers remain live through the modal call.
    // The second button is No, and Cancel also denies permission.
    let response = unsafe {
        MessageBoxW(
            ptr::null_mut(),
            message.as_ptr(),
            title.as_ptr(),
            MB_YESNOCANCEL | MB_DEFBUTTON2 | MB_ICONINFORMATION,
        )
    };
    if response == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(response == IDYES)
}

impl ProvisioningConsent {
    /// Called by the interactive helper's explicit setup action before loading Wintun.
    /// A Provider control packet cannot call or answer this local dialog.
    pub fn ask_interactively(
        binding: &LeaseBinding,
        deadline: Instant,
        active: impl Fn() -> bool,
    ) -> io::Result<Option<Self>> {
        if !binding.is_valid() || !active() || Instant::now() >= deadline {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let show = |value: &str| {
            value
                .chars()
                .flat_map(char::escape_default)
                .collect::<String>()
        };
        let text = format!(
            "Allow Centeral to create a Windows network adapter for this session?\r\n\r\nWintun may install or update its driver and remove legacy Wintun devices. Centeral will request removal of its new adapter when the session ends.\r\n\r\nApplication  {}\r\nAccount  {}\r\nPeer  {}\r\nSession  {}",
            show(&binding.owner_app_id),
            show(&binding.account_id),
            show(&binding.peer_id),
            show(&binding.session_id)
        );
        let confirmed = local_confirmation("Centeral adapter setup", &text)?;
        if !active() || Instant::now() >= deadline {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(if confirmed {
            ProvisioningConsent::from_confirmed_local_provisioning(binding.clone(), deadline)
        } else {
            None
        })
    }
}

impl ActivationConsent {
    /// Separate ordinary local approval for source selection and temporary
    /// suppression of DNS registration on this adapter. Default response is No.
    pub fn ask_interactively(
        binding: &LeaseBinding,
        adapter: AdapterIdentity,
        configuration: &ClientConfiguration,
        deadline: Instant,
        active: impl Fn() -> bool,
    ) -> io::Result<Option<Self>> {
        if configuration.network.ipv6.is_some() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let current = || {
            if !active() || Instant::now() >= deadline {
                return false;
            }
            let Ok(Some(admission)) = PACKET_ADMISSION.lookup(binding) else {
                return false;
            };
            if admission.stopped() {
                return false;
            }
            let mut parked = original();
            let Some(slot) = parked.exact(binding) else {
                return false;
            };
            let State::Owned(handle) = &slot.state else {
                return false;
            };
            slot.published == Some(adapter)
                && slot.backend.identity(handle) == Some(adapter)
                && !admission.stopped()
                && Instant::now() < deadline
        };
        if !current() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if AddressConsent::from_confirmed_local_addresses(
            binding.clone(),
            adapter,
            configuration,
            deadline,
        )
        .is_none()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let text = format!(
            "Allow Centeral to make IPv4 {}/32 available as a source address on the original VPN adapter (LUID {})?\r\n\r\nWindows can select this address for outgoing connections. Centeral will disable automatic DNS registration on this adapter before creating the address. The approval expires with this lease, at UTC Unix time {}.",
            configuration.network.ipv4,
            adapter.interface_luid(),
            configuration.expires_at_unix_seconds,
        );
        let confirmed = local_confirmation("Centeral VPN source address", &text)?;
        if !current() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if confirmed {
            Self::after_local_confirmation(binding.clone(), adapter, configuration, deadline)
                .map(Some)
                .ok_or_else(|| io::ErrorKind::Interrupted.into())
        } else {
            Ok(None)
        }
    }
}

impl AddressConsent {
    /// Separate ordinary local approval for the exact negotiated address set.
    pub fn ask_interactively(
        binding: &LeaseBinding,
        adapter: AdapterIdentity,
        configuration: &ClientConfiguration,
        deadline: Instant,
        active: impl Fn() -> bool,
    ) -> io::Result<Option<Self>> {
        if !active() || Instant::now() >= deadline {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if Self::from_confirmed_local_addresses(binding.clone(), adapter, configuration, deadline)
            .is_none()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let ipv6 = configuration
            .network
            .ipv6
            .map(|ip| format!("\r\nIPv6  {ip}/128"))
            .unwrap_or_default();
        let text = format!(
            "Allow Centeral to bring up the original Windows adapter and prepare these addresses for this session?\r\n\r\nIPv4  {}/32{}\r\nLease expiry (UTC Unix seconds)  {}\r\n\r\nThis request covers adapter address setup.",
            configuration.network.ipv4, ipv6, configuration.expires_at_unix_seconds,
        );
        let confirmed = local_confirmation("Centeral adapter addresses", &text)?;
        if !active() || Instant::now() >= deadline {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if confirmed {
            Self::from_confirmed_local_addresses(binding.clone(), adapter, configuration, deadline)
                .map(Some)
                .ok_or_else(|| io::ErrorKind::Interrupted.into())
        } else {
            Ok(None)
        }
    }
}

impl AddressConsent {
    /// The explicit forwarding-purpose helper asks this independently of the
    /// adapter and address decisions. The current setup-only modes never call it.
    pub fn ask_packet_forwarding(
        binding: &LeaseBinding,
        adapter: AdapterIdentity,
        configuration: &ClientConfiguration,
        deadline: Instant,
        active: impl Fn() -> bool,
    ) -> io::Result<bool> {
        let current = || {
            active()
                && Instant::now() < deadline
                && Self::from_confirmed_local_addresses(
                    binding.clone(),
                    adapter,
                    configuration,
                    deadline,
                )
                .is_some()
                && AdapterOwner::resume(binding).and_then(|owner| owner.published_identity())
                    == Some(adapter)
        };
        if !current() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let display = |value: &str| {
            value
                .chars()
                .flat_map(char::escape_default)
                .collect::<String>()
        };
        let ipv6 = configuration
            .network
            .ipv6
            .map(|ip| format!("\r\nIPv6  {ip}"))
            .unwrap_or_default();
        let message = format!(
            "Allow Centeral to forward IP packets for this VPN session through the negotiated peer?\r\n\r\nAccount  {}\r\nPeer  {}\r\nSession  {}\r\nApplication  {}\r\nIPv4  {}{}\r\nOriginal adapter LUID  {}\r\nLease expiry (UTC Unix seconds)  {}\r\n\r\nThis request covers packets for this session after its routes have been prepared.",
            display(&binding.account_id),
            display(&binding.peer_id),
            display(&binding.session_id),
            display(&binding.owner_app_id),
            configuration.network.ipv4,
            ipv6,
            adapter.interface_luid(),
            configuration.expires_at_unix_seconds
        );
        let confirmed = local_confirmation("Centeral VPN packet forwarding", &message)?;
        if !current() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(confirmed)
    }
}
