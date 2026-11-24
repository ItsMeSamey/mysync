//! Private transaction for one IPv4 default on the retained adapter.
use super::{AdapterIdentity, ReleaseState, Slot, State};
use crate::{address::AddressBackend, packet::SessionKey};
use centeral_sdk::{underlay::LeaseBinding, vpn::ClientConfiguration};
use std::{
    io,
    net::Ipv4Addr,
    num::NonZeroU64,
    sync::atomic::{AtomicBool, Ordering},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const MAX_DEFAULT_ROWS: usize = 4096;
// A route offset is added to the interface metric. Prefer the existing
// interface and a zero offset before requesting the minimum manual metric.
const ORIGINAL_ROUTE_METRIC: u32 = 0;
const ORIGINAL_INTERFACE_METRIC: u32 = 1;
const NETMGMT: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Ipv4DefaultSpec {
    pub(super) adapter: AdapterIdentity,
    pub(super) sample: Ipv4Addr,
    pub(super) source: Ipv4Addr,
    pub(super) metric: u32,
    pub(super) lifetime_seconds: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Ipv4DefaultRow {
    pub(super) luid: NonZeroU64,
    pub(super) interface_index: u32,
    pub(super) next_hop: Ipv4Addr,
    pub(super) metric: u32,
    pub(super) protocol: u32,
    pub(super) valid_lifetime: u32,
    pub(super) preferred_lifetime: u32,
}

impl Ipv4DefaultRow {
    // Lifetime counters are observations that can decay during readback.
    fn signature(self) -> (NonZeroU64, u32, Ipv4Addr, u32, u32) {
        (
            self.luid,
            self.interface_index,
            self.next_hop,
            self.metric,
            self.protocol,
        )
    }

    fn matches(self, spec: Ipv4DefaultSpec) -> bool {
        self.luid == spec.adapter.interface_luid()
            && self.interface_index != 0
            && self.next_hop.is_unspecified()
            && self.metric == spec.metric
            && self.protocol == NETMGMT
            && self.valid_lifetime > 0
            && self.valid_lifetime <= spec.lifetime_seconds
            && self.preferred_lifetime > 0
            && self.preferred_lifetime <= self.valid_lifetime
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct EffectiveIpv4Default {
    pub(super) row: Ipv4DefaultRow,
    pub(super) source: Ipv4Addr,
    pub(super) interface_metric: u32,
}

pub(super) enum CreateDefault {
    Created,
    Duplicate,
    Uncertain(io::Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Ipv4InterfaceMetric {
    pub(super) automatic: bool,
    pub(super) value: u32,
}

pub(super) trait RouteBackend: AddressBackend {
    fn original_ipv4_metric(&self, adapter: AdapterIdentity) -> io::Result<Ipv4InterfaceMetric>;
    fn foreign_default_metric(&self, row: Ipv4DefaultRow) -> io::Result<u32>;
    fn set_original_ipv4_metric(
        &self,
        adapter: AdapterIdentity,
        before: Ipv4InterfaceMetric,
        manual: u32,
        current: &impl Fn() -> bool,
    ) -> io::Result<()>;
    fn ipv4_default_rows(&self) -> io::Result<Vec<Ipv4DefaultRow>>;
    fn create_ipv4_default(
        &self,
        spec: Ipv4DefaultSpec,
        current: &impl Fn() -> Option<u32>,
    ) -> CreateDefault;
    fn observe_ipv4_default(&self, spec: Ipv4DefaultSpec) -> io::Result<EffectiveIpv4Default>;
}

// This capability is internal to the authenticated helper transaction.
pub(super) struct DefaultRouteConsent<'a> {
    pub(super) binding: &'a LeaseBinding,
    pub(super) original: &'a SessionKey,
    pub(super) adapter: AdapterIdentity,
    pub(super) sample: Ipv4Addr,
    pub(super) deadline: Instant,
    pub(super) revoked: &'a AtomicBool,
    pub(super) read_original: &'a dyn Fn() -> bool,
}

#[cfg(test)]
impl<'a> DefaultRouteConsent<'a> {
    pub(super) fn for_test(
        binding: &'a LeaseBinding,
        original: &'a SessionKey,
        adapter: AdapterIdentity,
        sample: Ipv4Addr,
        deadline: Instant,
        revoked: &'a AtomicBool,
    ) -> Self {
        Self {
            binding,
            original,
            adapter,
            sample,
            deadline,
            revoked,
            read_original: &|| true,
        }
    }
}

#[derive(Debug)]
pub(super) enum DefaultRouteError {
    ForeignBinding,
    Revoked,
    SourceUnavailable,
    ExistingRoute,
    Superseded,
    RetirementRequired,
    Native(io::Error),
}

#[derive(Default)]
pub(super) enum DefaultRouteState {
    #[default]
    Untouched,
    Entered(Ipv4DefaultSpec),
    Verified {
        spec: Ipv4DefaultSpec,
        selected: EffectiveIpv4Default,
        interface: Ipv4InterfaceMetric,
    },
    Retired(AdapterIdentity),
}

impl DefaultRouteState {
    pub(super) fn entered(&self) -> bool {
        !matches!(self, Self::Untouched)
    }
}

fn lease_lifetime(configuration: &ClientConfiguration) -> Option<u32> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    let seconds = std::time::Duration::from_secs(configuration.expires_at_unix_seconds)
        .checked_sub(now)?
        .as_secs();
    let seconds = u32::try_from(seconds).ok()?;
    (seconds != 0 && seconds < u32::MAX).then_some(seconds)
}

/// The original interface and its IPv4 default both observed absent after
/// stopping the tracked native packet session and closing the original adapter.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Ipv4DefaultAbsence {
    pub(super) binding: LeaseBinding,
    pub(super) adapter: AdapterIdentity,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Ipv4DefaultRetirement {
    NeverEntered,
    ForeignBinding,
    Pending,
    Verified(Ipv4DefaultAbsence),
}

impl<B: RouteBackend> Slot<B> {
    fn route_window(
        &mut self,
        consent: &DefaultRouteConsent<'_>,
        configuration: &ClientConfiguration,
        verify_registration: &impl Fn(&Self) -> bool,
    ) -> Result<u32, DefaultRouteError> {
        let current = || {
            (consent.read_original)()
                && !consent.revoked.load(Ordering::Acquire)
                && Instant::now() < consent.deadline
        };
        if !current()
            || !self.route_packet_session_current(consent.original, consent.adapter, &current)
        {
            return Err(DefaultRouteError::Revoked);
        }
        let State::Owned(handle) = &self.state else {
            return Err(DefaultRouteError::SourceUnavailable);
        };
        let observed = self.backend.identity(handle);
        self.observed.record(observed);
        if self.published != Some(consent.adapter)
            || observed != self.published
            || self.observed.unresolved
            || self.observed.identities[1].is_some()
            || !self
                .source_ipv4_current(consent.adapter, configuration.network.ipv4)
                .map_err(DefaultRouteError::Native)?
            || !verify_registration(self)
        {
            return Err(DefaultRouteError::SourceUnavailable);
        }
        if !current()
            || !self.route_packet_session_current(consent.original, consent.adapter, &current)
        {
            return Err(DefaultRouteError::Revoked);
        }
        lease_lifetime(configuration).ok_or(DefaultRouteError::Revoked)
    }

    pub(super) fn route_inventory(&self) -> Result<Vec<Ipv4DefaultRow>, DefaultRouteError> {
        let rows = self
            .backend
            .ipv4_default_rows()
            .map_err(DefaultRouteError::Native)?;
        if rows.len() > MAX_DEFAULT_ROWS {
            return Err(DefaultRouteError::Superseded);
        }
        Ok(rows)
    }

    fn foreign_metric_floor(
        &self,
        rows: &[Ipv4DefaultRow],
        adapter: AdapterIdentity,
    ) -> Result<Option<u32>, DefaultRouteError> {
        rows.iter()
            .filter(|row| row.luid != adapter.interface_luid())
            .try_fold(None, |floor, row| {
                let metric = self
                    .backend
                    .foreign_default_metric(*row)
                    .map_err(DefaultRouteError::Native)?;
                let cost = metric
                    .checked_add(row.metric)
                    .ok_or(DefaultRouteError::Superseded)?;
                Ok(Some(floor.map_or(cost, |prior: u32| prior.min(cost))))
            })
    }

    pub(super) fn verify_default(
        &self,
        spec: Ipv4DefaultSpec,
        resolvers: &[std::net::IpAddr],
    ) -> Result<EffectiveIpv4Default, DefaultRouteError> {
        let selected = self
            .backend
            .observe_ipv4_default(spec)
            .map_err(DefaultRouteError::Native)?;
        let rows = self.route_inventory()?;
        let mut exact = rows
            .iter()
            .filter(|row| row.luid == spec.adapter.interface_luid());
        let owned = exact.next().ok_or(DefaultRouteError::Superseded)?;
        let own_cost = selected
            .interface_metric
            .checked_add(owned.metric)
            .ok_or(DefaultRouteError::Superseded)?;
        if exact.next().is_some()
            || !owned.matches(spec)
            || !selected.row.matches(spec)
            || selected.row.signature() != owned.signature()
            || selected.source != spec.source
            || self
                .foreign_metric_floor(&rows, spec.adapter)?
                .is_some_and(|cost| own_cost >= cost)
        {
            return Err(DefaultRouteError::Superseded);
        }
        for address in resolvers {
            let std::net::IpAddr::V4(sample) = *address else {
                return Err(DefaultRouteError::SourceUnavailable);
            };
            if sample == spec.source {
                return Err(DefaultRouteError::SourceUnavailable);
            }
            if sample == spec.sample {
                continue;
            }
            let resolver = self
                .backend
                .observe_ipv4_default(Ipv4DefaultSpec { sample, ..spec })
                .map_err(DefaultRouteError::Native)?;
            if !resolver.row.matches(spec)
                || resolver.row.signature() != selected.row.signature()
                || resolver.source != selected.source
                || resolver.interface_metric != selected.interface_metric
            {
                return Err(DefaultRouteError::Superseded);
            }
        }
        Ok(selected)
    }

    pub(super) fn prepare_ipv4_default(
        &mut self,
        binding: &LeaseBinding,
        configuration: &ClientConfiguration,
        consent: &DefaultRouteConsent<'_>,
        verify_registration: impl Fn(&Self) -> bool,
    ) -> Result<EffectiveIpv4Default, DefaultRouteError> {
        if binding != &self.binding
            || binding != consent.binding
            || &consent.original.binding != binding
            || configuration.network.ipv6.is_some()
            || configuration.digest().ok().as_ref() != Some(&binding.config_digest)
            || consent.sample.is_unspecified()
            || consent.sample.is_loopback()
            || consent.sample.is_multicast()
            || consent.sample.is_broadcast()
            || consent.sample == configuration.network.ipv4
        {
            return Err(DefaultRouteError::ForeignBinding);
        }
        match std::mem::take(&mut self.ipv4_default) {
            DefaultRouteState::Untouched => {}
            DefaultRouteState::Verified {
                spec,
                selected,
                interface,
            } => {
                self.ipv4_default = DefaultRouteState::Entered(spec);
                if spec.adapter != consent.adapter || spec.sample != consent.sample {
                    return Err(DefaultRouteError::RetirementRequired);
                }
                self.route_window(consent, configuration, &verify_registration)?;
                let checked = self.verify_default(spec, &configuration.network.dns)?;
                if checked.row.signature() != selected.row.signature()
                    || checked.interface_metric != selected.interface_metric
                    || self
                        .backend
                        .original_ipv4_metric(spec.adapter)
                        .map_err(DefaultRouteError::Native)?
                        != interface
                {
                    return Err(DefaultRouteError::Superseded);
                }
                self.route_window(consent, configuration, &verify_registration)?;
                self.ipv4_default = DefaultRouteState::Verified {
                    spec,
                    selected: checked,
                    interface,
                };
                return Ok(checked);
            }
            state => {
                self.ipv4_default = state;
                return Err(DefaultRouteError::RetirementRequired);
            }
        }
        self.route_window(consent, configuration, &verify_registration)?;
        if configuration
            .network
            .dns
            .iter()
            .any(|address| !address.is_ipv4())
        {
            return Err(DefaultRouteError::SourceUnavailable);
        }
        let rows = self.route_inventory()?;
        if rows
            .iter()
            .any(|row| row.luid == consent.adapter.interface_luid())
        {
            return Err(DefaultRouteError::ExistingRoute);
        }
        let floor = self.foreign_metric_floor(&rows, consent.adapter)?;
        let before = self
            .backend
            .original_ipv4_metric(consent.adapter)
            .map_err(DefaultRouteError::Native)?;
        let lower = floor.is_some_and(|cost| before.value >= cost);
        if lower && floor.is_some_and(|cost| ORIGINAL_INTERFACE_METRIC >= cost) {
            return Err(DefaultRouteError::Superseded);
        }
        let lifetime_seconds = self.route_window(consent, configuration, &verify_registration)?;
        let spec = Ipv4DefaultSpec {
            adapter: consent.adapter,
            sample: consent.sample,
            source: configuration.network.ipv4,
            metric: ORIGINAL_ROUTE_METRIC,
            lifetime_seconds,
        };
        // The process check may block. Sample Stop, deadline, and the exact
        // packet gate afterwards, then sample the wall clock in either write.
        let current = || {
            (consent.read_original)()
                && !consent.revoked.load(Ordering::Acquire)
                && Instant::now() < consent.deadline
                && consent.original.check_admission().is_ok()
        };
        if lower {
            // Retain the original before the first possible metric mutation.
            self.ipv4_default = DefaultRouteState::Entered(spec);
            self.backend
                .set_original_ipv4_metric(spec.adapter, before, ORIGINAL_INTERFACE_METRIC, &|| {
                    current() && lease_lifetime(configuration).is_some()
                })
                .map_err(DefaultRouteError::Native)?;
            let actual = self
                .backend
                .original_ipv4_metric(spec.adapter)
                .map_err(DefaultRouteError::Native)?;
            if actual
                != (Ipv4InterfaceMetric {
                    automatic: false,
                    value: ORIGINAL_INTERFACE_METRIC,
                })
            {
                return Err(DefaultRouteError::Superseded);
            }
        }
        self.route_window(consent, configuration, &verify_registration)?;
        let rows = self.route_inventory()?;
        if rows
            .iter()
            .any(|row| row.luid == spec.adapter.interface_luid())
        {
            return Err(DefaultRouteError::ExistingRoute);
        }
        let metric = self
            .backend
            .original_ipv4_metric(spec.adapter)
            .map_err(DefaultRouteError::Native)?;
        if (lower
            && metric
                != (Ipv4InterfaceMetric {
                    automatic: false,
                    value: ORIGINAL_INTERFACE_METRIC,
                }))
            || self
                .foreign_metric_floor(&rows, spec.adapter)?
                .is_some_and(|cost| metric.value >= cost)
        {
            return Err(DefaultRouteError::Superseded);
        }
        // Duplicate or ambiguous CREATE results never adopt a row or retry.
        self.ipv4_default = DefaultRouteState::Entered(spec);
        match self.backend.create_ipv4_default(spec, &|| {
            if !current() {
                return None;
            }
            lease_lifetime(configuration).map(|remaining| remaining.min(spec.lifetime_seconds))
        }) {
            CreateDefault::Created => {}
            CreateDefault::Duplicate => return Err(DefaultRouteError::ExistingRoute),
            CreateDefault::Uncertain(error) => return Err(DefaultRouteError::Native(error)),
        }
        self.route_window(consent, configuration, &verify_registration)?;
        let selected = self.verify_default(spec, &configuration.network.dns)?;
        if selected.interface_metric != metric.value
            || self
                .backend
                .original_ipv4_metric(spec.adapter)
                .map_err(DefaultRouteError::Native)?
                != metric
        {
            return Err(DefaultRouteError::Superseded);
        }
        self.route_window(consent, configuration, &verify_registration)?;
        self.ipv4_default = DefaultRouteState::Verified {
            spec,
            selected,
            interface: metric,
        };
        Ok(selected)
    }

    // Future transaction may request this only after the original forwarding
    // worker is joined. close_after_packets_drained enforces the native session
    // barrier. Confirm route absence as well as original adapter absence.
    pub(super) fn retire_ipv4_default(&mut self, binding: &LeaseBinding) -> Ipv4DefaultRetirement {
        if binding != &self.binding {
            return Ipv4DefaultRetirement::ForeignBinding;
        }
        let adapter = match &self.ipv4_default {
            DefaultRouteState::Untouched => return Ipv4DefaultRetirement::NeverEntered,
            DefaultRouteState::Retired(adapter) => {
                return Ipv4DefaultRetirement::Verified(Ipv4DefaultAbsence {
                    binding: binding.clone(),
                    adapter: *adapter,
                });
            }
            DefaultRouteState::Entered(spec) | DefaultRouteState::Verified { spec, .. } => {
                spec.adapter
            }
        };
        if self.close_after_packets_drained() != ReleaseState::Closed {
            return Ipv4DefaultRetirement::Pending;
        }
        let Ok(rows) = self.route_inventory() else {
            return Ipv4DefaultRetirement::Pending;
        };
        if rows.iter().any(|row| row.luid == adapter.interface_luid()) {
            return Ipv4DefaultRetirement::Pending;
        }
        self.ipv4_default = DefaultRouteState::Retired(adapter);
        Ipv4DefaultRetirement::Verified(Ipv4DefaultAbsence {
            binding: binding.clone(),
            adapter,
        })
    }
}
