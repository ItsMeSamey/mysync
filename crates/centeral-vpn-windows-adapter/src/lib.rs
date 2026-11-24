//! Exact Windows adapter ownership for an authenticated and consented helper.
#![cfg(any(windows, test))]
#![deny(unsafe_op_in_unsafe_fn)]

use centeral_sdk::underlay::LeaseBinding;
use std::{
    io,
    num::NonZeroU64,
    time::{Duration, Instant},
};

mod address;
use address::AddressRecords;
pub use address::{
    ActivationConsent, AddressConsent, AddressDad, AddressDadFailure, AddressError,
    AddressPreparation,
};

#[doc(hidden)]
pub mod windows_nrpt;

mod dns_registration;
use dns_registration::RegistrationState;
pub use dns_registration::{DnsRegistrationConsent, DnsRegistrationPermit};

// Private until the authenticated route transaction owns entry and retirement.
#[allow(dead_code)]
mod route;
use route::DefaultRouteState;

mod packet;
use packet::SessionSlot;
pub use packet::{
    MAX_WINTUN_PACKET_BYTES, MAX_WINTUN_READ_WAIT, PacketError, PacketReadiness, PacketReceive,
    PacketSend, PacketStop,
};

#[cfg(windows)]
mod elevated_process;
#[cfg(windows)]
pub use elevated_process::{ElevatedAdapterProcess, launch_elevated_adapter_helper};
#[cfg(windows)]
mod installed_helper;
#[cfg(windows)]
pub use installed_helper::{
    installed_adapter_helper_path, verify_current_installed_adapter_helper,
    verify_current_installed_adapter_provider, verify_installed_adapter_helper,
    verify_installed_adapter_provider,
};
#[cfg(windows)]
mod native;
#[cfg(windows)]
pub use native::{
    AdapterOwner, InstalledWintun, Ipv4ActivationCleanup, Ipv4DefaultConsent,
    Ipv4DefaultObservation, PacketSession, WintunInitialization, WintunLoadError,
    ask_ipv4_dns_policy, ask_ipv4_dns_recovery,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdapterIdentity {
    luid: NonZeroU64,
    guid: [u8; 16],
}

impl AdapterIdentity {
    pub fn interface_luid(self) -> NonZeroU64 {
        self.luid
    }

    pub fn interface_guid(self) -> [u8; 16] {
        self.guid
    }
}

/// Local provisioning approval bound to the original operation and deadline.
/// Trusted helper code issues this after the authenticated handoff and a distinct
/// affirmative local decision authorizing Wintun initialization and adapter
/// provisioning. This value has no IPC representation.
pub struct ProvisioningConsent {
    binding: LeaseBinding,
    deadline: Instant,
}

impl ProvisioningConsent {
    pub fn from_confirmed_local_provisioning(
        binding: LeaseBinding,
        deadline: Instant,
    ) -> Option<Self> {
        (binding.is_valid() && Instant::now() < deadline).then_some(Self { binding, deadline })
    }
}

/// The trusted helper gives this to the adapter owner after its packet session and
/// all route/DNS references to the exact adapter have closed. An absent identity
/// is only for an operation that never exposed an adapter to another backend.
pub struct RoutesCleared {
    binding: LeaseBinding,
    adapter: Option<AdapterIdentity>,
}

impl RoutesCleared {
    pub fn from_confirmed_cleanup(binding: LeaseBinding, adapter: Option<AdapterIdentity>) -> Self {
        Self { binding, adapter }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProvisionError {
    ForeignBinding,
    ApprovalExpiredOrRevoked,
    OperationFinished,
    CreateNotStarted,
    CleanupPending,
}

/// Evidence limited to the adapter/address setup operation with no default
/// route attempt. A future routing transaction needs its own absence proof.
#[derive(Clone, Debug)]
pub struct SetupOnlyRetirementProof {
    binding: LeaseBinding,
    published: Option<AdapterIdentity>,
    observed_absent: [Option<AdapterIdentity>; 4],
}

impl SetupOnlyRetirementProof {
    pub fn binding(&self) -> &LeaseBinding {
        &self.binding
    }

    pub fn published_adapter(&self) -> Option<AdapterIdentity> {
        self.published
    }

    pub fn observed_interfaces_absent(&self) -> impl Iterator<Item = AdapterIdentity> + '_ {
        self.observed_absent.iter().flatten().copied()
    }
}

#[derive(Debug)]
pub enum SetupRetirement {
    Verified(SetupOnlyRetirementProof),
    ForeignBinding,
    Pending,
}

/// Absence of the original adapter after source-address preparation. This
/// receipt makes no statement about independent route or DNS policies.
#[derive(Debug)]
pub struct SourcePreparationAbsence {
    binding: LeaseBinding,
    adapter: AdapterIdentity,
}

impl SourcePreparationAbsence {
    pub fn binding(&self) -> &LeaseBinding {
        &self.binding
    }
    pub fn adapter(&self) -> AdapterIdentity {
        self.adapter
    }
}

#[derive(Debug)]
pub enum SourcePreparationRetirement {
    Verified(SourcePreparationAbsence),
    NeverEntered,
    ForeignBinding,
    Pending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleaseState {
    ForeignBinding,
    ReferencesNotCleared,
    CleanupPending,
    /// The exact owned adapter handle is consumed and every observed IP interface
    /// identity is absent. The separately installed driver is outside this receipt.
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CreateFailure {
    NotStarted,
    UnknownEffects,
}

trait Backend {
    type Handle;
    type Session;
    fn start_session(&self, adapter: &Self::Handle, capacity: u32) -> io::Result<Self::Session>;
    fn end_session(&self, session: Self::Session);
    fn receive_packet(
        &self,
        session: &Self::Session,
        output: &mut [u8],
    ) -> io::Result<PacketReceive>;
    fn send_packet(&self, session: &Self::Session, bytes: &[u8]) -> io::Result<PacketSend>;
    fn wait_readable(
        &self,
        session: &Self::Session,
        timeout: Duration,
    ) -> io::Result<PacketReadiness>;
    fn create(&self) -> Result<Self::Handle, CreateFailure>;
    fn identity(&self, handle: &Self::Handle) -> Option<AdapterIdentity>;
    fn all_interfaces_absent(&self, observed: &[Option<AdapterIdentity>]) -> bool;
    fn close(&self, handle: Self::Handle);
}

enum State<H> {
    Unstarted,
    Owned(H),
    RemovalUnconfirmed,
    Closed,
}

#[derive(Default)]
struct Observations {
    identities: [Option<AdapterIdentity>; 4],
    unresolved: bool,
}

impl Observations {
    fn record(&mut self, identity: Option<AdapterIdentity>) {
        let Some(identity) = identity else {
            self.unresolved = true;
            return;
        };
        if self.identities.contains(&Some(identity)) {
            return;
        }
        if let Some(empty) = self.identities.iter_mut().find(|value| value.is_none()) {
            *empty = Some(identity);
        } else {
            self.unresolved = true;
        }
    }
}

struct Slot<B: Backend> {
    binding: LeaseBinding,
    backend: B,
    state: State<B::Handle>,
    observed: Observations,
    packets: SessionSlot<B::Session>,
    addresses: AddressRecords,
    dns_registration: RegistrationState,
    ipv4_default: DefaultRouteState,
    published: Option<AdapterIdentity>,
}

impl<B: Backend> Slot<B> {
    fn new(binding: LeaseBinding, backend: B) -> Self {
        Self {
            binding,
            backend,
            state: State::Unstarted,
            observed: Observations::default(),
            packets: SessionSlot::default(),
            addresses: AddressRecords::default(),
            dns_registration: RegistrationState::default(),
            ipv4_default: DefaultRouteState::default(),
            published: None,
        }
    }

    fn provision(
        &mut self,
        binding: &LeaseBinding,
        consent: &ProvisioningConsent,
        original_current: impl Fn() -> bool,
    ) -> Result<AdapterIdentity, ProvisionError> {
        if binding != &self.binding || &consent.binding != binding {
            return Err(ProvisionError::ForeignBinding);
        }
        let current = || {
            !self.packets.original_admission_stopped()
                && Instant::now() < consent.deadline
                && original_current()
                && !self.packets.original_admission_stopped()
        };
        if !current() {
            return Err(ProvisionError::ApprovalExpiredOrRevoked);
        }
        if matches!(self.state, State::Unstarted) {
            // Park uncertainty before entering FFI and park the exact returned handle
            // before observing it or running caller code again.
            self.state = State::RemovalUnconfirmed;
            self.state = match self.backend.create() {
                Ok(handle) => State::Owned(handle),
                Err(CreateFailure::NotStarted) => {
                    self.state = State::Unstarted;
                    return Err(ProvisionError::CreateNotStarted);
                }
                Err(CreateFailure::UnknownEffects) => return Err(ProvisionError::CleanupPending),
            };
        }
        let handle = match &self.state {
            State::Owned(handle) => handle,
            State::Closed => return Err(ProvisionError::OperationFinished),
            _ => return Err(ProvisionError::CleanupPending),
        };
        let observed = self.backend.identity(handle);
        self.observed.record(observed);
        let Some(identity) = observed else {
            return Err(ProvisionError::CleanupPending);
        };
        if self.observed.unresolved
            || self.observed.identities[0] != Some(identity)
            || self.observed.identities[1].is_some()
        {
            return Err(ProvisionError::CleanupPending);
        }
        if !current() {
            return Err(ProvisionError::ApprovalExpiredOrRevoked);
        }
        self.published = Some(identity);
        Ok(identity)
    }

    fn release(&mut self, cleared: &RoutesCleared) -> ReleaseState {
        if cleared.binding != self.binding {
            return ReleaseState::ForeignBinding;
        }
        if self.ipv4_default.entered() || cleared.adapter != self.published {
            return ReleaseState::ReferencesNotCleared;
        }
        self.close_after_packets_drained()
    }

    fn close_after_packets_drained(&mut self) -> ReleaseState {
        if let Err(reason) = self.packets.before_adapter_release() {
            return reason;
        }
        if let State::Owned(handle) = &self.state {
            // Sample the live original, even when an earlier LUID is cached.
            self.observed.record(self.backend.identity(handle));
        }
        match std::mem::replace(&mut self.state, State::RemovalUnconfirmed) {
            State::Unstarted | State::Closed => {
                self.state = State::Closed;
                return ReleaseState::Closed;
            }
            State::Owned(handle) => self.backend.close(handle),
            State::RemovalUnconfirmed => {}
        }
        if !self.observed.unresolved
            && self.observed.identities[0].is_some()
            && self
                .backend
                .all_interfaces_absent(&self.observed.identities)
        {
            self.dns_registration.retire_after_adapter_absent();
            self.state = State::Closed;
            ReleaseState::Closed
        } else {
            ReleaseState::CleanupPending
        }
    }

    fn retire_adapter_setup(&mut self, binding: &LeaseBinding) -> SetupRetirement {
        if binding != &self.binding {
            return SetupRetirement::ForeignBinding;
        }
        if self.ipv4_default.entered() || self.addresses.source_addresses_attempted() {
            return SetupRetirement::Pending;
        }
        if self.dns_registration.entered() {
            return SetupRetirement::Pending;
        }
        if self.close_after_packets_drained() != ReleaseState::Closed {
            return SetupRetirement::Pending;
        }
        SetupRetirement::Verified(SetupOnlyRetirementProof {
            binding: self.binding.clone(),
            published: self.published,
            observed_absent: self.observed.identities,
        })
    }

    fn retire_source_preparation(&mut self, binding: &LeaseBinding) -> SourcePreparationRetirement {
        if binding != &self.binding {
            return SourcePreparationRetirement::ForeignBinding;
        }
        if self.ipv4_default.entered() {
            return SourcePreparationRetirement::Pending;
        }
        if !self.dns_registration.entered() {
            return SourcePreparationRetirement::NeverEntered;
        }
        let Some(adapter) = self.published else {
            return SourcePreparationRetirement::Pending;
        };
        if self.close_after_packets_drained() != ReleaseState::Closed {
            return SourcePreparationRetirement::Pending;
        }
        SourcePreparationRetirement::Verified(SourcePreparationAbsence {
            binding: binding.clone(),
            adapter,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdapterRetention {
    NoOperation,
    ForeignBinding,
    Initializing,
    InitializationUncertain,
    Parked,
    Closed,
}

// Held by the helper process, outside a command/future's ownership. The lookup
// key is the exact original binding; there is no native handle reconstruction.
enum Parking<B: Backend> {
    Empty,
    Initializing(LeaseBinding),
    InitializationUncertain(LeaseBinding),
    RetiredUnstarted(LeaseBinding),
    Parked(Slot<B>),
}

impl<B: Backend> Parking<B> {
    fn begin(&mut self, binding: &LeaseBinding) -> Result<(), AdapterRetention> {
        if !matches!(self, Self::Empty) {
            return Err(self.retention(binding));
        }
        *self = Self::Initializing(binding.clone());
        Ok(())
    }

    fn fail(&mut self, binding: &LeaseBinding) {
        if matches!(self, Self::Initializing(original) if original == binding) {
            *self = Self::InitializationUncertain(binding.clone());
        }
    }

    fn park(&mut self, binding: &LeaseBinding, backend: B) -> bool {
        if !matches!(self, Self::Initializing(original) if original == binding) {
            return false;
        }
        *self = Self::Parked(Slot::new(binding.clone(), backend));
        true
    }

    fn exact(&mut self, binding: &LeaseBinding) -> Option<&mut Slot<B>> {
        match self {
            Self::Parked(slot) if &slot.binding == binding => Some(slot),
            _ => None,
        }
    }

    fn release_original(&mut self, cleared: &RoutesCleared) -> ReleaseState {
        match self {
            Self::Empty => {
                if cleared.adapter.is_some() {
                    return ReleaseState::ReferencesNotCleared;
                }
                *self = Self::RetiredUnstarted(cleared.binding.clone());
                ReleaseState::Closed
            }
            Self::RetiredUnstarted(binding) if *binding == cleared.binding => {
                if cleared.adapter.is_none() {
                    ReleaseState::Closed
                } else {
                    ReleaseState::ReferencesNotCleared
                }
            }
            Self::Parked(slot) => slot.release(cleared),
            Self::Initializing(binding) | Self::InitializationUncertain(binding)
                if *binding == cleared.binding =>
            {
                ReleaseState::CleanupPending
            }
            _ => ReleaseState::ForeignBinding,
        }
    }

    fn retire_adapter_setup(&mut self, binding: &LeaseBinding) -> SetupRetirement {
        let never_created = || {
            SetupRetirement::Verified(SetupOnlyRetirementProof {
                binding: binding.clone(),
                published: None,
                observed_absent: [None; 4],
            })
        };
        match self {
            Self::Empty => {
                *self = Self::RetiredUnstarted(binding.clone());
                never_created()
            }
            Self::RetiredUnstarted(original) if original == binding => never_created(),
            Self::Initializing(original) | Self::InitializationUncertain(original)
                if original == binding =>
            {
                SetupRetirement::Pending
            }
            Self::Parked(slot) => slot.retire_adapter_setup(binding),
            _ => SetupRetirement::ForeignBinding,
        }
    }

    fn retention(&self, binding: &LeaseBinding) -> AdapterRetention {
        match self {
            Self::Empty => AdapterRetention::NoOperation,
            Self::Initializing(original) if original == binding => AdapterRetention::Initializing,
            Self::InitializationUncertain(original) if original == binding => {
                AdapterRetention::InitializationUncertain
            }
            Self::RetiredUnstarted(original) if original == binding => AdapterRetention::Closed,
            Self::Parked(slot) if &slot.binding == binding => {
                if matches!(slot.state, State::Closed) {
                    AdapterRetention::Closed
                } else {
                    AdapterRetention::Parked
                }
            }
            _ => AdapterRetention::ForeignBinding,
        }
    }
}

#[cfg(test)]
mod tests;

impl ProvisioningConsent {
    /// The ordinary local approval deadline also bounds publishing preparation.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }
}
