//! The retained original adapter side of explicit IPv4 activation.
use super::*;
use crate::route::{DefaultRouteConsent, DefaultRouteState, Ipv4DefaultRetirement, RouteBackend};
use crate::windows_nrpt::{WindowsDnsEffective, WindowsNrpt};
use std::{net::Ipv4Addr, sync::atomic::AtomicBool};

/// Retains the exact cleanup scope even if the DNS permit or original Provider is lost.
pub struct Ipv4ActivationCleanup {
    binding: LeaseBinding,
    adapter: AdapterIdentity,
}

/// Independent local approval for the original interface's default route.
pub struct Ipv4DefaultConsent {
    binding: LeaseBinding,
    adapter: AdapterIdentity,
    sample: Ipv4Addr,
    deadline: Instant,
}

impl Ipv4DefaultConsent {
    pub fn ask_interactively(
        binding: &LeaseBinding,
        adapter: AdapterIdentity,
        configuration: &ClientConfiguration,
        sample: Ipv4Addr,
        deadline: Instant,
        active: impl Fn() -> bool,
    ) -> io::Result<Option<Self>> {
        verify_current_installed_adapter_helper()?;
        let current = || {
            active()
                && Instant::now() < deadline
                && AdapterOwner::resume(binding).and_then(|owner| owner.published_identity())
                    == Some(adapter)
        };
        if !current()
            || configuration.network.ipv6.is_some()
            || sample.is_unspecified()
            || sample.is_loopback()
            || sample.is_multicast()
            || sample.is_broadcast()
            || sample == configuration.network.ipv4
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let prompt = format!(
            "Allow Centeral to add an IPv4 default route to the original VPN adapter (LUID {}) for this lease?\r\n\r\nWindows may use this adapter for outgoing IPv4 traffic when there is no more specific route. Centeral may lower this VPN adapter's IPv4 interface metric to 1 and turn off automatic metric selection for this adapter.\r\nSource address {}\r\nLease expiry (UTC Unix seconds) {}",
            adapter.interface_luid(),
            configuration.network.ipv4,
            configuration.expires_at_unix_seconds
        );
        let accepted = local_confirmation("Centeral VPN IPv4 default route", &prompt)?;
        if !current() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(accepted.then(|| Self {
            binding: binding.clone(),
            adapter,
            sample,
            deadline,
        }))
    }
}

#[derive(Clone, Copy)]
pub struct Ipv4DefaultObservation {
    pub source: Ipv4Addr,
    pub sample: Ipv4Addr,
    pub effective_metric: u32,
}

impl AdapterOwner {
    pub fn prepare_ipv4_activation_default(
        &mut self,
        binding: &LeaseBinding,
        configuration: &ClientConfiguration,
        packets: &PacketSession,
        source: &ActivationConsent,
        route: &Ipv4DefaultConsent,
        dns: &WindowsNrpt,
        revoked: &AtomicBool,
        original_current: impl Fn() -> bool,
    ) -> io::Result<Ipv4DefaultObservation> {
        let current = || !revoked.load(std::sync::atomic::Ordering::Acquire) && original_current();
        if binding != &self.0 || binding != &route.binding || dns.binding() != binding || !current()
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let (adapter, source_deadline) = source.scope();
        if adapter != route.adapter {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let deadline = source_deadline.min(route.deadline);
        let source_registration = DnsRegistrationConsent::from_confirmed_activation(
            binding.clone(),
            adapter,
            configuration,
            deadline,
        )
        .ok_or(io::ErrorKind::PermissionDenied)?;
        let mut parked = original();
        let slot = parked
            .exact(binding)
            .ok_or(io::ErrorKind::PermissionDenied)?;
        slot.check_source_address_scope(binding, configuration, source)
            .map_err(|error| io::Error::other(format!("source address scope: {error:?}")))?;
        if !slot.source_ipv4_current(adapter, configuration.network.ipv4)? {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let registration =
            slot.suppress_dns_registration(binding, &source_registration, &current)?;
        let consent = DefaultRouteConsent {
            binding,
            original: &packets.0,
            adapter,
            sample: route.sample,
            deadline,
            revoked,
            read_original: &current,
        };
        let observed = slot
            .prepare_ipv4_default(binding, configuration, &consent, |slot| {
                slot.dns_registration_current(&registration, binding, configuration, &current)
                    .is_ok()
            })
            .map_err(|error| io::Error::other(format!("IPv4 default observation: {error:?}")))?;
        let effective_metric = observed
            .interface_metric
            .checked_add(observed.row.metric)
            .ok_or(io::ErrorKind::InvalidData)?;
        Ok(Ipv4DefaultObservation {
            source: observed.source,
            sample: route.sample,
            effective_metric,
        })
    }

    /// Verify native best-route/source for every negotiated resolver before
    /// publishing NRPT, and again when changing packet admission state.
    pub fn observe_ipv4_activation_resolvers(
        &self,
        configuration: &ClientConfiguration,
        packets: &PacketSession,
        suspended: bool,
        original_current: impl Fn() -> bool,
    ) -> io::Result<()> {
        let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
        let current = &original_current;
        if !current()
            || configuration.digest().ok().as_ref() != Some(&self.0.config_digest)
            || configuration.network.dns.is_empty()
        {
            return Err(denied());
        }
        let mut parked = original();
        let slot = parked.exact(&self.0).ok_or_else(denied)?;
        let DefaultRouteState::Verified {
            spec,
            selected,
            interface,
        } = &slot.ipv4_default
        else {
            return Err(denied());
        };
        let spec = *spec;
        let packet_matches = || {
            if suspended {
                slot.packet_session_retained_and_sealed(&packets.0)
            } else {
                slot.route_packet_session_current(&packets.0, spec.adapter, current)
            }
        };
        let State::Owned(handle) = &slot.state else {
            return Err(denied());
        };
        if slot.published != Some(spec.adapter)
            || slot.backend.identity(handle) != Some(spec.adapter)
            || !packet_matches()
            || !slot.source_ipv4_current(spec.adapter, configuration.network.ipv4)?
        {
            return Err(denied());
        }
        let observed = slot
            .verify_default(spec, &configuration.network.dns)
            .map_err(|_| denied())?;
        if observed.interface_metric != selected.interface_metric
            || slot.backend.original_ipv4_metric(spec.adapter)? != *interface
            || !packet_matches()
            || slot.backend.identity(handle) != Some(spec.adapter)
            || !slot.source_ipv4_current(spec.adapter, configuration.network.ipv4)?
            || !current()
        {
            return Err(denied());
        }
        Ok(())
    }

    /// Seal one exact generation and synchronously drain native packet calls.
    /// Keeping the rings open preserves Wintun's media link for the owned route.
    pub fn seal_ipv4_activation_session(&self, packets: &PacketSession) -> bool {
        if packets.0.binding != self.0 {
            return false;
        }
        packets.0.mark_stopped();
        original()
            .exact(&self.0)
            .is_some_and(|slot| slot.seal_retained_packet_session(Some(&packets.0)))
    }

    /// Close admission independently of output delivery. Keep the interface
    /// linked while its DNS policy is owned or its removal is unverified.
    pub fn park_ipv4_activation(cleanup: &Ipv4ActivationCleanup) -> bool {
        let Ok(Some(admission)) = PACKET_ADMISSION.lookup(&cleanup.binding) else {
            return false;
        };
        admission.seal();
        original().exact(&cleanup.binding).is_some_and(|slot| {
            slot.published == Some(cleanup.adapter) && slot.seal_retained_packet_session(None)
        })
    }

    pub fn verify_ipv4_suspension(
        &self,
        packets: &PacketSession,
        configuration: &ClientConfiguration,
        dns: &WindowsNrpt,
        effective: &WindowsDnsEffective,
        current: impl Fn() -> bool,
    ) -> io::Result<()> {
        if dns.binding() != &self.0 || effective.binding() != &self.0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.observe_ipv4_activation_resolvers(configuration, packets, true, &current)?;
        dns.verify(effective, &current)?;
        self.observe_ipv4_activation_resolvers(configuration, packets, true, &current)
    }

    pub fn retain_ipv4_activation_cleanup(
        binding: &LeaseBinding,
        adapter: AdapterIdentity,
        dns: &WindowsNrpt,
    ) -> Option<Ipv4ActivationCleanup> {
        (dns.binding() == binding
            && Self::resume(binding).and_then(|owner| owner.published_identity()) == Some(adapter))
        .then(|| Ipv4ActivationCleanup {
            binding: binding.clone(),
            adapter,
        })
    }

    /// Close and re-observe only the original activation adapter. An absent
    /// Provider or lost response never supplies cleanup evidence.
    pub fn retire_ipv4_activation(cleanup: &Ipv4ActivationCleanup) -> bool {
        let binding = &cleanup.binding;
        let adapter = cleanup.adapter;
        if Self::stop_packets_for_original(binding) != PacketStop::Closed {
            return false;
        }
        let mut parked = original();
        let Some(slot) = parked.exact(binding) else {
            return false;
        };
        if slot.published != Some(adapter) {
            return false;
        }
        match slot.retire_ipv4_default(binding) {
            Ipv4DefaultRetirement::Verified(proof) => {
                &proof.binding == binding && proof.adapter == adapter
            }
            Ipv4DefaultRetirement::NeverEntered => {
                slot.close_after_packets_drained() == ReleaseState::Closed
                    && slot.backend.ipv4_default_rows().is_ok_and(|rows| {
                        rows.iter().all(|row| row.luid != adapter.interface_luid())
                    })
            }
            _ => false,
        }
    }
}

/// Confirm the actual negotiated DNS policy independently of route approval.
/// DNS activation can affect applications across the Windows DNS Client service.
pub fn ask_ipv4_dns_policy(
    configuration: &ClientConfiguration,
    active: impl Fn() -> bool,
) -> io::Result<bool> {
    verify_current_installed_adapter_helper()?;
    if !active() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let servers = configuration
        .network
        .dns
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let message = format!(
        "Apply this VPN's negotiated DNS policy to the Windows DNS Client while this lease is active?\r\n\r\nPolicy  {:?}\r\nName servers  {}\r\nLease expiry (UTC Unix seconds)  {}",
        configuration.dns_policy, servers, configuration.expires_at_unix_seconds
    );
    let confirmed = local_confirmation("Centeral Windows DNS policy", &message)?;
    if !active() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(confirmed)
}

/// Explicit local permission to reconcile only the previous durable VPN DNS
/// rule owned by this profile. No adapter or new DNS rule is requested.
pub fn ask_ipv4_dns_recovery(active: impl Fn() -> bool) -> io::Result<bool> {
    verify_current_installed_adapter_helper()?;
    if !active() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let confirmed = local_confirmation(
        "Centeral VPN DNS recovery",
        "Check for and remove the retained DNS policy from an interrupted Centeral VPN connection for this profile?\r\n\r\nCenteral will only remove its verified previous rule after confirming the original helper and DNS worker have exited.",
    )?;
    if !active() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(confirmed)
}
