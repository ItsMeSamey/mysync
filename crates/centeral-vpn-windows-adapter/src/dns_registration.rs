//! Dynamic DNS registration for the newly created original adapter only.
use super::AdapterIdentity;
use centeral_sdk::{underlay::LeaseBinding, vpn::ClientConfiguration};
use std::{
    io,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

/// Local consent for suppression on the exact original adapter and IPv4 lease.
pub struct DnsRegistrationConsent {
    pub(super) binding: LeaseBinding,
    pub(super) adapter: AdapterIdentity,
    pub(super) deadline: Instant,
    pub(super) expires_at: u64,
}

impl DnsRegistrationConsent {
    pub(super) fn from_confirmed_activation(
        binding: LeaseBinding,
        adapter: AdapterIdentity,
        configuration: &ClientConfiguration,
        deadline: Instant,
    ) -> Option<Self> {
        (binding.is_valid()
            && Instant::now() < deadline
            && lease_live(configuration.expires_at_unix_seconds)
            && configuration.network.ipv6.is_none()
            && configuration.digest().ok().as_ref() == Some(&binding.config_digest))
        .then_some(Self {
            binding,
            adapter,
            deadline,
            expires_at: configuration.expires_at_unix_seconds,
        })
    }
}

/// Evidence of suppression on the original adapter. The owner must recheck the
/// current setting and binding immediately before entering native address creation.
pub struct DnsRegistrationPermit {
    pub(super) binding: LeaseBinding,
    pub(super) adapter: AdapterIdentity,
    pub(super) deadline: Instant,
    pub(super) expires_at: u64,
}

#[derive(Default)]
pub(super) enum RegistrationState {
    #[default]
    Untouched,
    WriteEntered,
    Verified,
    Retired,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum RegistrationReadback {
    Enabled,
    Disabled,
    Unspecified,
}

pub(super) fn lease_live(expires_at: u64) -> bool {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .is_ok_and(|now| now.as_secs() < expires_at)
}

pub(super) trait RegistrationIo {
    fn identity(&self) -> Option<AdapterIdentity>;
    fn read_registration(&self, adapter: AdapterIdentity) -> io::Result<RegistrationReadback>;
    fn suppress_registration(&self, adapter: AdapterIdentity) -> io::Result<()>;
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "original interface DNS registration is unverified",
    )
}

fn check_original(
    io: &impl RegistrationIo,
    adapter: AdapterIdentity,
    current: &impl Fn() -> bool,
) -> io::Result<()> {
    if !current() || io.identity() != Some(adapter) || !current() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn read_original(
    io: &impl RegistrationIo,
    adapter: AdapterIdentity,
    current: &impl Fn() -> bool,
) -> io::Result<RegistrationReadback> {
    check_original(io, adapter, current)?;
    let enabled = io.read_registration(adapter)?;
    check_original(io, adapter, current)?;
    Ok(enabled)
}

impl RegistrationState {
    pub(super) fn prepare(
        &mut self,
        io: &impl RegistrationIo,
        adapter: AdapterIdentity,
        current: &impl Fn() -> bool,
    ) -> io::Result<()> {
        match self {
            Self::WriteEntered | Self::Retired => return Err(invalid()),
            Self::Verified => return self.verify(io, adapter, current),
            Self::Untouched => (),
        }
        if read_original(io, adapter, current)? != RegistrationReadback::Disabled {
            check_original(io, adapter, current)?;
            // A failing or delayed Set can still have entered the OS. No retry
            // will apply it to another adapter or treat uncertainty as verified.
            *self = Self::WriteEntered;
            io.suppress_registration(adapter)?;
            if read_original(io, adapter, current)? != RegistrationReadback::Disabled {
                return Err(invalid());
            }
        }
        *self = Self::Verified;
        Ok(())
    }

    pub(super) fn verify(
        &self,
        io: &impl RegistrationIo,
        adapter: AdapterIdentity,
        current: &impl Fn() -> bool,
    ) -> io::Result<()> {
        if !matches!(self, Self::Verified)
            || read_original(io, adapter, current)? != RegistrationReadback::Disabled
        {
            return Err(invalid());
        }
        Ok(())
    }

    pub(super) fn entered(&self) -> bool {
        !matches!(self, Self::Untouched)
    }

    pub(super) fn retire_after_adapter_absent(&mut self) {
        // Suppression belongs only to the new adapter, including an ambiguous
        // write. Removing that adapter avoids reconstructing private/inherited
        // state and never re-enables registration while its addresses exist.
        if self.entered() {
            *self = Self::Retired;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, num::NonZeroU64};

    struct Model {
        original: AdapterIdentity,
        visible: Cell<AdapterIdentity>,
        enabled: Cell<bool>,
        writes: Cell<usize>,
        fail_set: bool,
        replace_after_set: bool,
    }

    fn adapter(n: u8) -> AdapterIdentity {
        AdapterIdentity {
            luid: NonZeroU64::new(u64::from(n)).unwrap(),
            guid: [n; 16],
        }
    }

    impl Model {
        fn new() -> Self {
            Self {
                original: adapter(1),
                visible: Cell::new(adapter(1)),
                enabled: Cell::new(true),
                writes: Cell::new(0),
                fail_set: false,
                replace_after_set: false,
            }
        }
    }

    impl RegistrationIo for Model {
        fn identity(&self) -> Option<AdapterIdentity> {
            Some(self.visible.get())
        }
        fn read_registration(&self, _: AdapterIdentity) -> io::Result<RegistrationReadback> {
            Ok(if self.enabled.get() {
                RegistrationReadback::Enabled
            } else {
                RegistrationReadback::Disabled
            })
        }
        fn suppress_registration(&self, requested: AdapterIdentity) -> io::Result<()> {
            assert_eq!(self.original, requested);
            self.writes.set(self.writes.get() + 1);
            self.enabled.set(false);
            if self.replace_after_set {
                self.visible.set(AdapterIdentity {
                    guid: [2; 16],
                    ..self.original
                });
            }
            if self.fail_set {
                return Err(io::ErrorKind::Other.into());
            }
            Ok(())
        }
    }

    #[test]
    fn successful_suppression_requires_current_readback_without_rewriting() {
        let model = Model::new();
        let mut state = RegistrationState::default();
        state.prepare(&model, model.original, &|| true).unwrap();
        state.verify(&model, model.original, &|| true).unwrap();
        model.enabled.set(true);
        assert!(state.verify(&model, model.original, &|| true).is_err());
        assert!(state.prepare(&model, model.original, &|| true).is_err());
        assert_eq!(model.writes.get(), 1);
    }

    #[test]
    fn ambiguous_write_or_replaced_guid_never_yields_an_admission_permit() {
        for (fail_set, replace_after_set) in [(true, false), (false, true)] {
            let model = Model {
                fail_set,
                replace_after_set,
                ..Model::new()
            };
            let mut state = RegistrationState::default();
            assert!(state.prepare(&model, model.original, &|| true).is_err());
            assert!(matches!(state, RegistrationState::WriteEntered));
            assert!(state.prepare(&model, model.original, &|| true).is_err());
            assert!(state.verify(&model, model.original, &|| true).is_err());
            assert_eq!(model.writes.get(), 1);
            state.retire_after_adapter_absent();
            assert!(matches!(state, RegistrationState::Retired));
            assert!(state.prepare(&model, model.original, &|| true).is_err());
        }
    }

    #[test]
    fn absent_registration_readback_cannot_be_used_as_disabled() {
        struct MissingFlag(Cell<usize>);
        impl RegistrationIo for MissingFlag {
            fn identity(&self) -> Option<AdapterIdentity> {
                Some(adapter(1))
            }
            fn read_registration(&self, _: AdapterIdentity) -> io::Result<RegistrationReadback> {
                Ok(RegistrationReadback::Unspecified)
            }
            fn suppress_registration(&self, _: AdapterIdentity) -> io::Result<()> {
                self.0.set(self.0.get() + 1);
                Ok(())
            }
        }
        let model = MissingFlag(Cell::new(0));
        let mut state = RegistrationState::default();
        assert!(state.prepare(&model, adapter(1), &|| true).is_err());
        assert!(state.verify(&model, adapter(1), &|| true).is_err());
        assert_eq!(model.0.get(), 1);
    }

    #[test]
    fn revoked_or_foreign_interface_is_never_written() {
        let model = Model::new();
        let mut state = RegistrationState::default();
        assert!(state.prepare(&model, model.original, &|| false).is_err());
        model.visible.set(adapter(2));
        assert!(state.prepare(&model, model.original, &|| true).is_err());
        assert_eq!(model.writes.get(), 0);
    }
}
