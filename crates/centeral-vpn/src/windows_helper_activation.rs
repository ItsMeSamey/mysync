//! Exact original helper dispatch for explicit IPv4 activation.
use super::{
    AdapterCleanup, AdapterOwner, AdapterReceipt, WindowsAdapterStage, invalid, window_open,
    within_operation,
};
use crate::windows_adapter_protocol::windows_forward_wire::{self, NativeRead, PacketDevice};
use crate::windows_adapter_protocol::{
    AdapterMessage as Frame, AddressDecisionOutcome, Ipv4ActivationOutcome, Ipv4ActivationProfile,
    Ipv4ActivationUnavailableReason, Ipv4DnsRecoveryOutcome, read_adapter_message,
    recover_ipv4_activation_cleanup, write_adapter_message,
};
use centeral_sdk::vpn::ClientConfiguration;
use centeral_vpn_windows_adapter::{
    ActivationConsent, AddressConsent, Ipv4DefaultConsent, PacketReceive, PacketSession,
    ask_ipv4_dns_policy, ask_ipv4_dns_recovery, windows_nrpt::WindowsNrpt,
};
use std::{
    cell::RefCell,
    io,
    net::Ipv4Addr,
    os::windows::ffi::OsStringExt,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::time::{Instant, sleep_until, timeout_at};

const ACK_WINDOW: Duration = Duration::from_secs(10);
// Pre-Start packets can fill the 256 KiB Wintun ring. Refuse activation if
// concurrent writes prevent a bounded drain instead of forwarding old data.
const START_DISCARD_LIMIT: usize = 16_384;
const START_DISCARD_BUDGET: Duration = Duration::from_millis(300);

pub(super) async fn reject_unavailable(
    stage: &mut WindowsAdapterStage,
    reason: Ipv4ActivationUnavailableReason,
) -> io::Result<AdapterCleanup> {
    let frame = Frame::Ipv4ActivationUnavailable {
        binding: stage.binding.clone(),
        reason,
    };
    let ack = within_operation(
        stage.deadline.min(Instant::now() + ACK_WINDOW),
        stage.stopped.clone(),
        async {
            let mut pipe = stage.provider.channel();
            write_adapter_message(&mut pipe, &frame).await?;
            read_adapter_message(&mut pipe).await
        },
    )
    .await?;
    if !matches!(ack, Frame::TerminalAck { binding, adapter: None } if binding == stage.binding) {
        return Err(invalid());
    }
    stage.provider.revalidate()?;
    Ok(AdapterCleanup::Closed)
}

fn verify_profile(
    stage: &WindowsAdapterStage,
    profile: &Ipv4ActivationProfile,
) -> io::Result<PathBuf> {
    stage.check_current()?;
    if profile.user_sid != stage.provider_sid {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let path = PathBuf::from(std::ffi::OsString::from_wide(&profile.path));
    if !path.is_absolute()
        || WindowsNrpt::profile_identity(&path)? != (profile.volume_serial, profile.file_id)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    stage.check_current()?;
    Ok(path)
}

pub(super) async fn recover_dns_only(
    stage: &mut WindowsAdapterStage,
    profile: &Ipv4ActivationProfile,
) -> io::Result<AdapterCleanup> {
    // This branch runs before Wintun initialization and never enables routes
    // or changes DNS for the current operation.
    let path = verify_profile(stage, profile)?;
    let outcome = match ask_ipv4_dns_recovery(|| stage.check_current().is_ok()) {
        Ok(false) => Ipv4DnsRecoveryOutcome::Declined,
        Ok(true) => {
            stage.check_current()?;
            match WindowsNrpt::recover_local_profile(
                &path,
                (profile.volume_serial, profile.file_id),
                &stage.provider_sid,
                &stage.binding.account_id,
                &stage.binding.owner_app_id,
                || stage.check_current().is_ok(),
            ) {
                Ok(()) => Ipv4DnsRecoveryOutcome::Reconciled,
                Err(_) => Ipv4DnsRecoveryOutcome::Pending,
            }
        }
        Err(_) => Ipv4DnsRecoveryOutcome::Pending,
    };
    stage.provider.revalidate()?;
    let report = Frame::Ipv4DnsRecoveryReported {
        binding: stage.binding.clone(),
        outcome,
    };
    let ack = timeout_at(Instant::now() + ACK_WINDOW, async {
        let mut pipe = stage.provider.channel();
        write_adapter_message(&mut pipe, &report).await?;
        read_adapter_message(&mut pipe).await
    })
    .await
    .map_err(|_| io::ErrorKind::TimedOut)??;
    if !matches!(ack, Frame::TerminalAck { binding, adapter: None } if binding == stage.binding) {
        return Err(invalid());
    }
    stage.provider.revalidate()?;
    // The current operation has no adapter; a separate reported Pending
    // means the durable previous DNS debt still exists.
    Ok(AdapterCleanup::Closed)
}

pub(super) enum Probe {
    Available(PathBuf),
    Unavailable(Ipv4ActivationUnavailableReason),
}

pub(super) fn probe(
    stage: &WindowsAdapterStage,
    configuration: &ClientConfiguration,
    profile: &Ipv4ActivationProfile,
) -> io::Result<Probe> {
    use Ipv4ActivationUnavailableReason::{
        DnsJournalInaccessible, DnsPolicyUnavailable, DnsRecoveryRequired,
    };
    let path = verify_profile(stage, profile)?;
    match WindowsNrpt::probe_profile(
        &path,
        (profile.volume_serial, profile.file_id),
        &stage.provider_sid,
    ) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            return Ok(Probe::Unavailable(DnsRecoveryRequired));
        }
        Err(_) => return Ok(Probe::Unavailable(DnsJournalInaccessible)),
    }
    if configuration.network.dns.is_empty()
        || configuration
            .network
            .dns
            .iter()
            .any(|resolver| !resolver.is_ipv4())
        || WindowsNrpt::probe(configuration).is_err()
    {
        Ok(Probe::Unavailable(DnsPolicyUnavailable))
    } else {
        Ok(Probe::Available(path))
    }
}

pub(super) async fn serve(
    stage: &mut WindowsAdapterStage,
    adapter: AdapterReceipt,
    configuration: &ClientConfiguration,
    expiry: u64,
    sample: Ipv4Addr,
    profile_path: PathBuf,
    profile: Ipv4ActivationProfile,
    cleanup_deadline: Instant,
) -> io::Result<AdapterCleanup> {
    let Some(mut owner) = AdapterOwner::resume(&stage.binding) else {
        return Err(invalid());
    };
    let Some(original) = owner.published_identity().filter(|original| {
        original.interface_luid() == adapter.interface_luid
            && original.interface_guid() == adapter.interface_guid
    }) else {
        return Err(invalid());
    };
    let current = |stage: &WindowsAdapterStage| {
        stage.check_current().is_ok()
            && super::addresses::validate_live_configuration(&stage.binding, configuration, expiry)
                .is_ok()
    };
    if !current(stage) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let local = (|| -> io::Result<_> {
        let Some(source) = ActivationConsent::ask_interactively(
            &stage.binding,
            original,
            configuration,
            stage.deadline.into_std(),
            || current(stage),
        )?
        else {
            return Ok(None);
        };
        let Some(route) = Ipv4DefaultConsent::ask_interactively(
            &stage.binding,
            original,
            configuration,
            sample,
            stage.deadline.into_std(),
            || current(stage),
        )?
        else {
            return Ok(None);
        };
        if !ask_ipv4_dns_policy(configuration, || current(stage))?
            || !AddressConsent::ask_packet_forwarding(
                &stage.binding,
                original,
                configuration,
                stage.deadline.into_std(),
                || current(stage),
            )?
        {
            return Ok(None);
        }
        Ok(Some((source, route)))
    })();
    let decision = match &local {
        Ok(Some(_)) => AddressDecisionOutcome::Approved,
        Ok(None) => AddressDecisionOutcome::Declined,
        Err(_) => AddressDecisionOutcome::Failed,
    };
    let decision_msg = Frame::Ipv4ActivationDecision {
        binding: stage.binding.clone(),
        adapter,
        decision,
    };
    let reply_deadline = cleanup_deadline.min(Instant::now() + ACK_WINDOW);
    stage.provider.revalidate()?;
    timeout_at(
        reply_deadline,
        write_adapter_message(&mut stage.provider.channel(), &decision_msg),
    )
    .await
    .map_err(|_| io::ErrorKind::TimedOut)??;
    let Some((source, route)) = local.ok().flatten() else {
        return stage.publish_cleanup(cleanup_deadline, None, true).await;
    };
    let commit = stage.receive().await?;
    if matches!(commit, Frame::Close { ref binding, adapter: Some(echo) }
        if binding == &stage.binding && echo == adapter)
    {
        return stage.publish_cleanup(cleanup_deadline, None, true).await;
    }
    if !matches!(commit, Frame::CommitIpv4Activation { binding, adapter: echo } if binding == stage.binding && echo == adapter)
    {
        return Err(invalid());
    }
    if !current(stage) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    // Retain the DNS journal and stronger cleanup scope before any attempt.
    let dns = WindowsNrpt::open(
        &profile_path,
        (profile.volume_serial, profile.file_id),
        &stage.provider_sid,
        &stage.binding,
    )?;
    stage.activation_cleanup = Some(
        AdapterOwner::retain_ipv4_activation_cleanup(&stage.binding, original, &dns)
            .ok_or_else(invalid)?,
    );
    stage.activation_dns = Some(dns);
    // Open the original Wintun media session for DAD. The SDK packet lane is
    // not established yet and this stage never reads or writes any packets.
    let packets = owner
        .start_packet_session(
            original,
            configuration.clone(),
            stage.deadline.into_std(),
            || current(stage),
        )
        .map_err(|error| io::Error::other(format!("original packet reservation: {error:?}")))?;
    let binding = &stage.binding;
    let deadline = stage.deadline;
    let stopped = stage.stopped.clone();
    let mut stop = stopped.clone();
    let (pipe, peer) = stage.provider.control_parts()?;
    let (mut read, mut write) = tokio::io::split(pipe);
    let revoked = AtomicBool::new(false);
    let current = || {
        window_open(deadline, &stopped).is_ok()
            && peer().is_ok()
            && super::addresses::validate_live_configuration(binding, configuration, expiry).is_ok()
    };
    let dns = stage.activation_dns.as_mut().ok_or_else(invalid)?;
    let mut effective = None;
    let token = stage.activation_cleanup.as_ref().ok_or_else(invalid)?;
    enum Next {
        Cleaned(AdapterCleanup, Instant),
        Start,
        Suspend,
    }
    let next = 'activation: {
        let command = read_adapter_message(&mut read);
        tokio::pin!(command);
        let wait_for_stop = async {
            tokio::select! { _ = stop.wait_for(|value| *value) => {}, _ = sleep_until(deadline) => {} }
        };
        tokio::pin!(wait_for_stop);
        let mut poll = true;
        let mut reported = false;
        let consumed_close = loop {
            tokio::select! { biased;
                result = &mut command => {
                    match result? {
                        Frame::Close { binding: echo, adapter: Some(receipt) } if &echo == binding && receipt == adapter => break true,
                        Frame::StartForwarding { binding: echo, adapter: receipt } if &echo == binding && receipt == adapter && reported => {
                            break 'activation Next::Start;
                        }
                        Frame::SuspendIpv4Activation { binding: echo, adapter: receipt } if &echo == binding && receipt == adapter => {
                            break 'activation Next::Suspend;
                        }
                        _ => return Err(invalid()),
                    }
                }
                _ = &mut wait_for_stop => break false,
                _ = tokio::time::sleep(Duration::from_millis(250)), if poll => {
                    if !current() { break false; }
                    let result = match owner.prepare_source_addresses(binding, configuration, &source, &current) {
                        Ok(found) if !found.is_preferred() => continue,
                        Ok(_) => (|| -> io::Result<_> {
                            let observed = owner.prepare_ipv4_activation_default(binding, configuration, &packets,
                                &source, &route, dns, &revoked, &current)?;
                            owner.observe_ipv4_activation_resolvers(configuration, &packets, false, &current)?;
                            let policy = dns.activate(binding, configuration, &current)?;
                            if policy.binding() != binding || policy.policy() != configuration.dns_policy { return Err(invalid()); }
                            // No publication occurred until every negotiated resolver
                            // selected the original owned default and expected source.
                            dns.verify(&policy, &current)?;
                            owner.observe_ipv4_activation_resolvers(configuration, &packets, false, &current)?;
                            let dns_policy = policy.policy();
                            effective = Some(policy);
                            Ok(Ipv4ActivationOutcome::Observed { source: observed.source, sample: observed.sample,
                                effective_metric: observed.effective_metric, dns_policy })
                        })(),
                        Err(error) => Err(io::Error::other(format!("source preparation: {error:?}"))),
                    };
                    let outcome = result.unwrap_or(Ipv4ActivationOutcome::Failed);
                    if !current() { break false; }
                    let report = Frame::Ipv4ActivationReported { binding: binding.clone(), adapter, outcome };
                    timeout_at(cleanup_deadline.min(Instant::now() + ACK_WINDOW), write_adapter_message(&mut write, &report)).await
                        .map_err(|_| io::ErrorKind::TimedOut)??;
                    poll = false;
                    reported = outcome != Ipv4ActivationOutcome::Failed;
                    if !reported { let _ = AdapterOwner::park_ipv4_activation(token); }
                }
            }
        };
        revoked.store(true, Ordering::Release);
        if !consumed_close {
            let _ = AdapterOwner::park_ipv4_activation(token);
            match command.await? {
                Frame::Close {
                    binding: echo,
                    adapter: Some(receipt),
                } if &echo == binding && receipt == adapter => {}
                Frame::SuspendIpv4Activation {
                    binding: echo,
                    adapter: receipt,
                } if &echo == binding && receipt == adapter => {
                    break 'activation Next::Suspend;
                }
                _ => return Err(invalid()),
            }
        }
        stage.activation_disabling = true;
        let cleanup = retry(token, Some(&mut *dns), binding);
        let reply_deadline = Instant::now() + ACK_WINDOW;
        peer()?;
        timeout_at(
            reply_deadline,
            write_adapter_message(&mut write, &terminal(binding, adapter, cleanup)),
        )
        .await
        .map_err(|_| io::ErrorKind::TimedOut)??;
        Next::Cleaned(cleanup, reply_deadline)
    };
    if let Next::Cleaned(cleanup, reply_deadline) = next {
        return finish_after_terminal(
            &mut read,
            &mut write,
            binding,
            adapter,
            reply_deadline,
            cleanup,
            None,
            &peer,
            token,
            dns,
        )
        .await;
    }
    let start = matches!(next, Next::Start);
    let packet = RefCell::new(Some(packets));
    if start {
        // Start is separate from the native observation. Only the authenticated
        // Provider can issue it after the ordinary SDK session is established.
        let observed_dns = effective.as_ref().ok_or_else(invalid)?;
        let session = packet.borrow();
        let packets = session.as_ref().ok_or_else(invalid)?;
        let mut discard = vec![0; usize::from(configuration.network.mtu)];
        let discard_deadline = deadline.min(Instant::now() + START_DISCARD_BUDGET);
        let mut drained = false;
        for _ in 0..START_DISCARD_LIMIT {
            if Instant::now() >= discard_deadline || !current() {
                break;
            }
            match packets
                .try_receive(&mut discard, &current)
                .map_err(|_| invalid())?
            {
                PacketReceive::Empty => {
                    drained = true;
                    break;
                }
                PacketReceive::Packet(_) | PacketReceive::Discarded => {}
            }
        }
        if !drained || !current() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        owner.observe_ipv4_activation_resolvers(configuration, packets, false, &current)?;
        dns.verify(observed_dns, &current)?;
        owner.observe_ipv4_activation_resolvers(configuration, packets, false, &current)?;
        AdapterOwner::mark_forwarding_entered(binding, original)?;
        drop(session);
        {
            let inner = super::addresses::OriginalDevice {
                binding,
                packet: &packet,
                current: &current,
                forwarding_consent: true,
            };
            let mut device = RetainedDevice {
                inner,
                owner: &owner,
                packet: &packet,
            };
            let started = Frame::ForwardingStarted {
                binding: binding.clone(),
                adapter,
            };
            if let Err(error) = timeout_at(
                deadline.min(Instant::now() + ACK_WINDOW),
                write_adapter_message(&mut write, &started),
            )
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))
            .and_then(|result| result)
            {
                let _ = device.stop();
                return Err(error);
            }
            windows_forward_wire::serve_helper(
                &mut read,
                &mut write,
                configuration,
                &mut device,
                &peer,
            )
            .await?;
        }
    } else {
        // No SDK/native packet loop has started. Seal the reserved rings and
        // respond to the original Provider's already-consumed Suspend.
        let supported = packet.borrow().as_ref().is_some_and(|session| {
            owner.seal_ipv4_activation_session(session)
                && effective.as_ref().is_some_and(|observed| {
                    owner
                        .verify_ipv4_suspension(session, configuration, dns, observed, &current)
                        .is_ok()
                })
        });
        publish_suspension(&mut write, binding, adapter, supported, &peer).await?;
    }
    // Binary Stop stopped the packet worker on the exact original rings. The
    // original adapter and DNS remain held until a separate explicit Close.
    loop {
        let frame = read_adapter_message(&mut read).await?;
        peer()?;
        match frame {
            Frame::Close {
                binding: echo,
                adapter: Some(receipt),
            } if &echo == binding && receipt == adapter => break,
            Frame::SuspendIpv4Activation {
                binding: echo,
                adapter: receipt,
            } if &echo == binding && receipt == adapter => {
                let supported = packet.borrow().as_ref().is_some_and(|packets| {
                    effective.as_ref().is_some_and(|observed| {
                        owner
                            .verify_ipv4_suspension(packets, configuration, dns, observed, &current)
                            .is_ok()
                    })
                });
                publish_suspension(&mut write, binding, adapter, supported, &peer).await?;
            }
            _ => return Err(invalid()),
        }
    }
    stage.activation_disabling = true;
    revoked.store(true, Ordering::Release);
    let cleanup = retry(token, Some(&mut *dns), binding);
    let reply_deadline = Instant::now() + ACK_WINDOW;
    peer()?;
    timeout_at(
        reply_deadline,
        write_adapter_message(&mut write, &terminal(binding, adapter, cleanup)),
    )
    .await
    .map_err(|_| io::ErrorKind::TimedOut)??;
    finish_after_terminal(
        &mut read,
        &mut write,
        binding,
        adapter,
        reply_deadline,
        cleanup,
        None,
        &peer,
        token,
        dns,
    )
    .await
}

async fn publish_suspension(
    write: &mut (impl tokio::io::AsyncWrite + Unpin),
    binding: &centeral_sdk::underlay::LeaseBinding,
    adapter: AdapterReceipt,
    supported: bool,
    peer: &impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    let reply = if supported {
        Frame::Ipv4ActivationSuspended {
            binding: binding.clone(),
            adapter,
        }
    } else {
        Frame::Ipv4ActivationSuspensionIncomplete {
            binding: binding.clone(),
            adapter,
        }
    };
    peer()?;
    timeout_at(
        Instant::now() + ACK_WINDOW,
        write_adapter_message(write, &reply),
    )
    .await
    .map_err(|_| io::ErrorKind::TimedOut)?
}

struct RetainedDevice<'a, F> {
    inner: super::addresses::OriginalDevice<'a, F>,
    owner: &'a AdapterOwner,
    packet: &'a RefCell<Option<PacketSession>>,
}

impl<F: Fn() -> bool> PacketDevice for RetainedDevice<'_, F> {
    fn has_forwarding_consent(&self) -> bool {
        self.inner.has_forwarding_consent()
    }
    fn active(&self) -> bool {
        self.inner.active()
    }
    fn receive(&mut self, output: &mut [u8]) -> io::Result<NativeRead> {
        self.inner.receive(output)
    }
    fn send(&mut self, packet: &[u8]) -> io::Result<bool> {
        self.inner.send(packet)
    }
    fn stop(&mut self) -> io::Result<()> {
        if self
            .packet
            .borrow()
            .as_ref()
            .is_some_and(|session| self.owner.seal_ipv4_activation_session(session))
        {
            Ok(())
        } else {
            Err(invalid())
        }
    }
}

pub(super) fn retry(
    token: &centeral_vpn_windows_adapter::Ipv4ActivationCleanup,
    dns: Option<&mut WindowsNrpt>,
    binding: &centeral_sdk::underlay::LeaseBinding,
) -> AdapterCleanup {
    if !AdapterOwner::park_ipv4_activation(token)
        || !dns.is_some_and(|dns| {
            dns.retire(binding)
                .is_ok_and(|proof| proof.binding() == binding)
        })
    {
        return AdapterCleanup::Pending;
    }
    if AdapterOwner::retire_ipv4_activation(token) {
        AdapterCleanup::Closed
    } else {
        AdapterCleanup::Pending
    }
}

fn terminal(
    binding: &centeral_sdk::underlay::LeaseBinding,
    adapter: AdapterReceipt,
    cleanup: AdapterCleanup,
) -> Frame {
    match cleanup {
        AdapterCleanup::Closed => Frame::Ipv4ActivationClosed {
            binding: binding.clone(),
            adapter,
        },
        AdapterCleanup::Pending => Frame::CleanupPending {
            binding: binding.clone(),
            adapter: Some(adapter),
        },
    }
}

async fn finish_after_terminal(
    read: &mut (impl tokio::io::AsyncRead + Unpin),
    write: &mut (impl tokio::io::AsyncWrite + Unpin),
    binding: &centeral_sdk::underlay::LeaseBinding,
    adapter: AdapterReceipt,
    deadline: Instant,
    cleanup: AdapterCleanup,
    first: Option<Frame>,
    peer: impl Fn() -> io::Result<()>,
    token: &centeral_vpn_windows_adapter::Ipv4ActivationCleanup,
    dns: &mut WindowsNrpt,
) -> io::Result<AdapterCleanup> {
    let ack = match first {
        Some(Frame::Close {
            binding: b,
            adapter: Some(a),
        }) if &b == binding && a == adapter => None,
        first => first,
    };
    let ack = match ack {
        Some(ack) => ack,
        None => timeout_at(deadline, read_adapter_message(read))
            .await
            .map_err(|_| io::ErrorKind::TimedOut)??,
    };
    if !matches!(ack, Frame::TerminalAck { binding: b, adapter: Some(a) } if &b == binding && a == adapter)
    {
        return Err(invalid());
    }
    peer()?;
    if cleanup == AdapterCleanup::Pending {
        recover_ipv4_activation_cleanup(read, write, binding, adapter, peer, || {
            retry(token, Some(&mut *dns), binding)
        })
        .await?;
    }
    Ok(AdapterCleanup::Closed)
}
