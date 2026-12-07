//! Create-only negotiated addresses scoped to the original adapter.
//! Source eligibility must be chosen before creating any address: IP Helper's
//! Set call ignores the creation stamp, so read-then-Set cannot guard replacement.
use super::{AdapterIdentity, Backend, Slot, State};
use centeral_sdk::{underlay::LeaseBinding, vpn::ClientConfiguration};
use std::{
    io,
    net::IpAddr,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Local approval issued by the trusted helper after the address-specific
/// decision. No wire packet can create it. The original adapter and negotiated
/// configuration are already part of the authenticated lease.
pub struct AddressConsent {
    binding: LeaseBinding,
    adapter: AdapterIdentity,
    deadline: Instant,
}

impl AddressConsent {
    pub fn from_confirmed_local_addresses(
        binding: LeaseBinding,
        adapter: AdapterIdentity,
        configuration: &ClientConfiguration,
        deadline: Instant,
    ) -> Option<Self> {
        if binding.is_valid()
            && Instant::now() < deadline
            && configuration.digest().ok().as_ref() == Some(&binding.config_digest)
            && lifetime(configuration).is_some()
        {
            Some(Self {
                binding,
                adapter,
                deadline,
            })
        } else {
            None
        }
    }
}

/// Local approval to create source-eligible IPv4 and suppress DNS registration
/// on the exact original adapter for the negotiated lease.
pub struct ActivationConsent(AddressConsent);

#[cfg(windows)]
impl ActivationConsent {
    pub(super) fn after_local_confirmation(
        binding: LeaseBinding,
        adapter: AdapterIdentity,
        configuration: &ClientConfiguration,
        deadline: Instant,
    ) -> Option<Self> {
        if configuration.network.ipv6.is_some() {
            return None;
        }
        AddressConsent::from_confirmed_local_addresses(binding, adapter, configuration, deadline)
            .map(Self)
    }

    pub(super) fn scope(&self) -> (AdapterIdentity, Instant) {
        (self.0.adapter, self.0.deadline)
    }
}

#[cfg(test)]
impl ActivationConsent {
    pub(super) fn for_test(consent: AddressConsent) -> Self {
        Self(consent)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AddressPurpose {
    Isolated,
    SourceEligible,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressDad {
    Tentative,
    Preferred,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddressPreparation {
    pub ipv4: AddressDad,
    pub ipv6: Option<AddressDad>,
}

impl AddressPreparation {
    pub fn is_preferred(self) -> bool {
        self.ipv4 == AddressDad::Preferred
            && self.ipv6.is_none_or(|dad| dad == AddressDad::Preferred)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressDadFailure {
    Duplicate,
    Deprecated,
    Invalid,
}

#[derive(Debug)]
pub enum AddressError {
    ForeignBinding,
    ConfigMismatch,
    AdapterUnavailable,
    RetireOriginal,
    Registration(io::Error),
    Revoked,
    Collision(IpAddr),
    UnexpectedReadback(IpAddr),
    Dad {
        address: IpAddr,
        failure: AddressDadFailure,
    },
    Native {
        address: IpAddr,
        error: io::Error,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct AddressSpec {
    pub(super) adapter: AdapterIdentity,
    pub(super) address: IpAddr,
    purpose: AddressPurpose,
}

impl AddressSpec {
    pub(super) fn skip_as_source(self) -> bool {
        self.purpose == AddressPurpose::Isolated
    }

    pub(super) fn prefix(self) -> u8 {
        if self.address.is_ipv4() { 32 } else { 128 }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Readback {
    Exact {
        stamp: i64,
        dad: Result<AddressDad, AddressDadFailure>,
        valid_seconds: u32,
        preferred_seconds: u32,
        skip_as_source: bool,
    },
    Other,
    Absent,
}

pub(super) enum CreateAddress {
    Created,
    Collision,
    Failed(io::Error),
}

pub(super) trait AddressBackend: Backend {
    fn read_address(&self, spec: AddressSpec) -> io::Result<Readback>;
    fn foreign_address_exists(&self, spec: AddressSpec) -> io::Result<bool>;
    fn create_address(&self, spec: AddressSpec, valid_seconds: u32) -> CreateAddress;
}

#[derive(Clone, Copy, Default)]
enum AddressRecord {
    #[default]
    Unstarted,
    Attempted,
    Created {
        stamp: Option<i64>,
        maximum_lifetime: u32,
    },
    Collision,
    Unverified,
    DadFailed(AddressDadFailure),
}

#[derive(Default)]
pub(super) struct AddressRecords {
    records: [AddressRecord; 2],
    purpose: Option<AddressPurpose>,
    retirement_required: bool,
}

impl AddressRecords {
    pub(super) fn source_addresses_attempted(&self) -> bool {
        self.purpose == Some(AddressPurpose::SourceEligible)
    }
}

fn lifetime(configuration: &ClientConfiguration) -> Option<u32> {
    remaining_lifetime(configuration, SystemTime::now())
}

fn remaining_lifetime(configuration: &ClientConfiguration, now: SystemTime) -> Option<u32> {
    let now = now.duration_since(UNIX_EPOCH).ok()?;
    let left = Duration::from_secs(configuration.expires_at_unix_seconds).checked_sub(now)?;
    let seconds = u32::try_from(left.as_secs()).ok()?;
    // IP Helper reserves u32::MAX for an infinite lifetime.
    (seconds > 0 && seconds < u32::MAX).then_some(seconds)
}

// The final authority read can include synchronous native DNS/identity I/O.
// Sample both clocks only after it returns, then recheck the cheap sticky Stop.
fn source_create_lifetime(
    configuration: &ClientConfiguration,
    deadline: Instant,
    recheck_authority: impl FnOnce() -> bool,
    clock: impl FnOnce() -> (SystemTime, Instant),
    stopped: impl FnOnce() -> bool,
) -> Option<u32> {
    if !recheck_authority() {
        return None;
    }
    let (wall, monotonic) = clock();
    if monotonic >= deadline || stopped() {
        return None;
    }
    remaining_lifetime(configuration, wall)
}

impl<B: AddressBackend> Slot<B> {
    pub(super) fn prepare_addresses(
        &mut self,
        binding: &LeaseBinding,
        configuration: &ClientConfiguration,
        consent: &AddressConsent,
        original_current: impl Fn() -> bool,
    ) -> Result<AddressPreparation, AddressError> {
        if binding != &self.binding {
            return Err(AddressError::ForeignBinding);
        }
        if self.dns_registration.entered() {
            return Err(AddressError::RetireOriginal);
        }
        self.configure_addresses(
            binding,
            configuration,
            consent,
            AddressPurpose::Isolated,
            |_| original_current(),
        )
    }

    // Kept internal so native callers cannot omit the retained registration gate.
    // Address preparation alone never authorizes forwarding.
    pub(super) fn prepare_source_addresses(
        &mut self,
        binding: &LeaseBinding,
        configuration: &ClientConfiguration,
        consent: &ActivationConsent,
        original_current: impl Fn(&Self) -> bool,
    ) -> Result<AddressPreparation, AddressError> {
        self.configure_addresses(
            binding,
            configuration,
            &consent.0,
            AddressPurpose::SourceEligible,
            original_current,
        )
    }

    fn configure_addresses(
        &mut self,
        binding: &LeaseBinding,
        configuration: &ClientConfiguration,
        consent: &AddressConsent,
        purpose: AddressPurpose,
        original_current: impl Fn(&Self) -> bool,
    ) -> Result<AddressPreparation, AddressError> {
        self.validate_address_scope(binding, configuration, consent, purpose)?;
        let result = self.configure_families(configuration, consent, purpose, &original_current);
        if purpose == AddressPurpose::SourceEligible
            && result.is_err()
            && self.addresses.purpose == Some(purpose)
        {
            // At least one create was attempted. Treat any side effect or
            // lost readback as debt until the original handle is retired.
            self.addresses.retirement_required = true;
        }
        result
    }

    #[cfg(windows)]
    pub(super) fn check_source_address_scope(
        &self,
        binding: &LeaseBinding,
        configuration: &ClientConfiguration,
        consent: &ActivationConsent,
    ) -> Result<(), AddressError> {
        self.validate_address_scope(
            binding,
            configuration,
            &consent.0,
            AddressPurpose::SourceEligible,
        )?;
        if self.addresses.purpose.is_none()
            && self
                .addresses
                .records
                .iter()
                .any(|record| !matches!(record, AddressRecord::Unstarted))
        {
            return Err(AddressError::RetireOriginal);
        }
        Ok(())
    }

    fn validate_address_scope(
        &self,
        binding: &LeaseBinding,
        configuration: &ClientConfiguration,
        consent: &AddressConsent,
        purpose: AddressPurpose,
    ) -> Result<(), AddressError> {
        if binding != &self.binding || binding != &consent.binding {
            return Err(AddressError::ForeignBinding);
        }
        if configuration.digest().ok().as_ref() != Some(&binding.config_digest) {
            return Err(AddressError::ConfigMismatch);
        }
        if self.addresses.retirement_required
            || self
                .addresses
                .purpose
                .is_some_and(|existing| existing != purpose)
        {
            return Err(AddressError::RetireOriginal);
        }
        Ok(())
    }

    fn configure_families(
        &mut self,
        configuration: &ClientConfiguration,
        consent: &AddressConsent,
        purpose: AddressPurpose,
        original_current: &impl Fn(&Self) -> bool,
    ) -> Result<AddressPreparation, AddressError> {
        let adapter = consent.adapter;
        let v4 = AddressSpec {
            adapter,
            address: configuration.network.ipv4.into(),
            purpose,
        };
        let mut ipv4 = self.prepare_address(0, v4, configuration, consent, original_current)?;
        let ipv6 = configuration
            .network
            .ipv6
            .map(|address| {
                self.prepare_address(
                    1,
                    AddressSpec {
                        adapter,
                        address: address.into(),
                        purpose,
                    },
                    configuration,
                    consent,
                    original_current,
                )
            })
            .transpose()?;
        if ipv6.is_some() {
            // Re-observe IPv4 after the second-family work. A fully owned
            // first family here can only be read, never created again.
            ipv4 = self.prepare_address(0, v4, configuration, consent, original_current)?;
        }
        self.address_window(configuration, consent, original_current)?;
        Ok(AddressPreparation { ipv4, ipv6 })
    }

    pub(super) fn source_ipv4_current(
        &self,
        adapter: AdapterIdentity,
        ipv4: std::net::Ipv4Addr,
    ) -> io::Result<bool> {
        if self.addresses.retirement_required
            || self.addresses.purpose != Some(AddressPurpose::SourceEligible)
        {
            return Ok(false);
        }
        let AddressRecord::Created {
            stamp: Some(owned),
            maximum_lifetime,
        } = self.addresses.records[0]
        else {
            return Ok(false);
        };
        let spec = AddressSpec {
            adapter,
            address: ipv4.into(),
            purpose: AddressPurpose::SourceEligible,
        };
        if self.backend.foreign_address_exists(spec)? {
            return Ok(false);
        }
        let readback = self.backend.read_address(spec)?;
        Ok(matches!(readback, Readback::Exact {
            stamp, dad: Ok(AddressDad::Preferred), valid_seconds, preferred_seconds, skip_as_source: false,
        } if stamp == owned && valid_seconds <= maximum_lifetime
            && preferred_seconds > 0 && preferred_seconds <= valid_seconds))
    }

    fn address_window(
        &mut self,
        configuration: &ClientConfiguration,
        consent: &AddressConsent,
        original_current: &impl Fn(&Self) -> bool,
    ) -> Result<u32, AddressError> {
        if self.packets.original_admission_stopped()
            || Instant::now() >= consent.deadline
            || !original_current(self)
        {
            return Err(AddressError::Revoked);
        }
        let State::Owned(handle) = &self.state else {
            return Err(AddressError::AdapterUnavailable);
        };
        let observed = self.backend.identity(handle);
        self.observed.record(observed);
        if self.published != Some(consent.adapter)
            || observed != self.published
            || self.observed.unresolved
            || self.observed.identities[1].is_some()
        {
            return Err(AddressError::AdapterUnavailable);
        }
        if self.packets.original_admission_stopped() || Instant::now() >= consent.deadline {
            return Err(AddressError::Revoked);
        }
        lifetime(configuration).ok_or(AddressError::Revoked)
    }

    fn prepare_address(
        &mut self,
        slot: usize,
        spec: AddressSpec,
        configuration: &ClientConfiguration,
        consent: &AddressConsent,
        original_current: &impl Fn(&Self) -> bool,
    ) -> Result<AddressDad, AddressError> {
        let native = |error| AddressError::Native {
            address: spec.address,
            error,
        };
        let collision = AddressError::Collision(spec.address);
        self.address_window(configuration, consent, original_current)?;
        match self.addresses.records[slot] {
            AddressRecord::Collision => return Err(collision),
            AddressRecord::Unverified => {
                return Err(AddressError::UnexpectedReadback(spec.address));
            }
            AddressRecord::DadFailed(failure) => {
                return Err(AddressError::Dad {
                    address: spec.address,
                    failure,
                });
            }
            _ => {}
        }
        if self.backend.foreign_address_exists(spec).map_err(native)? {
            self.addresses.records[slot] = AddressRecord::Collision;
            return Err(collision);
        }
        if !matches!(self.addresses.records[slot], AddressRecord::Created { .. }) {
            if !matches!(
                self.backend.read_address(spec).map_err(native)?,
                Readback::Absent
            ) {
                self.addresses.records[slot] = AddressRecord::Collision;
                return Err(collision);
            }
            let valid_seconds = self.address_window(configuration, consent, original_current)?;
            let valid_seconds = if spec.purpose == AddressPurpose::SourceEligible {
                let remaining = source_create_lifetime(
                    configuration,
                    consent.deadline,
                    || original_current(self),
                    || (SystemTime::now(), Instant::now()),
                    || self.packets.original_admission_stopped(),
                )
                .ok_or(AddressError::Revoked)?;
                valid_seconds.min(remaining)
            } else {
                valid_seconds
            };
            // Park before crossing the native edge. Any failed/uncertain call
            // must corroborate absence before retaking the create path.
            self.addresses.purpose = Some(spec.purpose);
            self.addresses.records[slot] = AddressRecord::Attempted;
            match self.backend.create_address(spec, valid_seconds) {
                CreateAddress::Created => {
                    self.addresses.records[slot] = AddressRecord::Created {
                        stamp: None,
                        maximum_lifetime: valid_seconds,
                    }
                }
                CreateAddress::Collision => {
                    self.addresses.records[slot] = AddressRecord::Collision;
                    return Err(collision);
                }
                CreateAddress::Failed(error) => return Err(native(error)),
            }
        }
        self.address_window(configuration, consent, original_current)?;
        let AddressRecord::Created {
            stamp: captured,
            maximum_lifetime,
        } = self.addresses.records[slot]
        else {
            return Err(AddressError::UnexpectedReadback(spec.address));
        };
        let (stamp, dad, valid_seconds, preferred_seconds) =
            match self.backend.read_address(spec).map_err(native)? {
                Readback::Exact {
                    stamp,
                    dad,
                    valid_seconds,
                    preferred_seconds,
                    skip_as_source,
                } if skip_as_source == spec.skip_as_source() => {
                    (stamp, dad, valid_seconds, preferred_seconds)
                }
                Readback::Exact { .. } | Readback::Absent | Readback::Other => {
                    self.addresses.records[slot] = AddressRecord::Unverified;
                    return Err(AddressError::UnexpectedReadback(spec.address));
                }
            };
        if stamp <= 0
            || captured.is_some_and(|first| first != stamp)
            || valid_seconds > maximum_lifetime
            || preferred_seconds > valid_seconds
            || dad == Ok(AddressDad::Preferred) && preferred_seconds == 0
        {
            self.addresses.records[slot] = AddressRecord::Unverified;
            return Err(AddressError::UnexpectedReadback(spec.address));
        }
        self.addresses.records[slot] = AddressRecord::Created {
            stamp: Some(stamp),
            maximum_lifetime,
        };
        if self.backend.foreign_address_exists(spec).map_err(native)? {
            self.addresses.records[slot] = AddressRecord::Collision;
            return Err(collision);
        }
        self.address_window(configuration, consent, original_current)?;
        match dad {
            Ok(observed) => Ok(observed),
            Err(failure) => {
                self.addresses.records[slot] = AddressRecord::DadFailed(failure);
                Err(AddressError::Dad {
                    address: spec.address,
                    failure,
                })
            }
        }
    }
}

#[cfg(test)]
mod expiry_tests {
    use super::*;
    use centeral_sdk::vpn::{ClientDnsPolicy, ExitDestinationPolicy, ExitNetwork};
    use std::cell::Cell;

    #[test]
    fn source_address_create_uses_lease_and_deadline_after_final_authority_read() {
        let configuration = ClientConfiguration {
            network: ExitNetwork {
                mtu: 1280,
                ipv4: "100.64.0.2".parse().unwrap(),
                ipv6: None,
                dns: vec![],
                dns_service: None,
            },
            access: ExitDestinationPolicy::InternetOnly,
            expires_at_unix_seconds: 100,
            dns_policy: ClientDnsPolicy::ExitOnly,
        };
        let start = Instant::now();
        let deadline = start + Duration::from_secs(10);
        let wall = Cell::new(90);
        let monotonic = Cell::new(start);
        let clock = || {
            (
                UNIX_EPOCH + Duration::from_secs(wall.get()),
                monotonic.get(),
            )
        };
        let live = || false;
        assert_eq!(
            source_create_lifetime(
                &configuration,
                deadline,
                || {
                    wall.set(97);
                    true
                },
                clock,
                live
            ),
            Some(3)
        );
        assert_eq!(
            source_create_lifetime(
                &configuration,
                deadline,
                || {
                    wall.set(100);
                    true
                },
                clock,
                live
            ),
            None
        );
        assert_eq!(
            source_create_lifetime(
                &configuration,
                deadline,
                || {
                    wall.set(97);
                    monotonic.set(deadline);
                    true
                },
                clock,
                live
            ),
            None
        );
        monotonic.set(start);
        assert_eq!(
            source_create_lifetime(&configuration, deadline, || true, clock, || true),
            None
        );
    }
}
