//! Helper side of the adapter-only stage on the authenticated attachment.
use super::{attach_to_provider, invalid, window_open, within_operation};
use crate::windows_adapter_protocol::{
    AdapterCleanup, AdapterFailureBoundary, AdapterMessage, AdapterReceipt,
    close_prepared_helper_adapter, read_adapter_message, recover_helper_cleanup,
    write_adapter_message,
};
use centeral_sdk::underlay::{LeaseBinding, wire::Hello};
use centeral_vpn_windows_adapter::windows_nrpt::WindowsNrpt;
use centeral_vpn_windows_adapter::{
    AdapterOwner, InstalledWintun, Ipv4ActivationCleanup, SetupRetirement, WintunLoadError,
};
use centeral_vpn_windows_peer::{ConnectedProvider, PipeName, ProcessIdentity};
use std::io;
#[path = "windows_helper_activation.rs"]
mod activation;
#[path = "windows_helper_addresses.rs"]
mod addresses;
use tokio::{
    sync::watch,
    time::{Instant, sleep_until, timeout_at},
};

pub use centeral_vpn_windows_adapter::ProvisioningConsent;

/// The helper retains this setup-only stage through verified local retirement.
/// Address preparation can own a Wintun media session. This stage starts no
/// forwarding loop and makes no default-route or DNS changes.
#[must_use = "retain the original adapter stage through confirmed cleanup"]
pub struct WindowsAdapterStage {
    provider: ConnectedProvider,
    binding: LeaseBinding,
    deadline: Instant,
    stopped: watch::Receiver<bool>,
    served: bool,
    receipt: Option<AdapterReceipt>,
    provider_sid: Vec<u8>,
    activation_dns: Option<WindowsNrpt>,
    activation_cleanup: Option<Ipv4ActivationCleanup>,
    activation_disabling: bool,
}

/// Authenticate the normal original attachment and retain its exact Provider connection.
pub async fn attach_adapter_to_provider(
    name: &PipeName,
    provider: &ProcessIdentity,
    hello: Hello,
    deadline: Instant,
    stopped: watch::Receiver<bool>,
) -> io::Result<WindowsAdapterStage> {
    let binding = hello.binding.clone();
    let provider_sid = provider.parts().2.to_vec();
    let provider = attach_to_provider(name, provider, hello, deadline, stopped.clone()).await?;
    Ok(WindowsAdapterStage {
        provider,
        binding,
        deadline,
        stopped,
        served: false,
        receipt: None,
        provider_sid,
        activation_dns: None,
        activation_cleanup: None,
        activation_disabling: false,
    })
}

impl WindowsAdapterStage {
    /// Serve the single adapter negotiation. `consent` is supplied by the helper's
    /// ordinary local approval flow after authentication. `cleanup_deadline` only
    /// bounds delivery of the cleanup receipt, independently of `stage_deadline`.
    pub async fn serve_adapter_stage(
        &mut self,
        consent: ProvisioningConsent,
        stage_deadline: Instant,
        cleanup_deadline: Instant,
    ) -> io::Result<AdapterCleanup> {
        self.serve_with_decision(stage_deadline, cleanup_deadline, None, move |_| {
            Ok(Some(consent))
        })
        .await
    }
    /// The locally launched interactive helper presents one ordinary user decision.
    /// Call this on the dedicated helper UI thread; the Provider has independent Stop.
    pub async fn serve_after_local_setup_click(
        &mut self,
        stage_deadline: Instant,
        cleanup_deadline: Instant,
        lease_expiry: u64,
    ) -> io::Result<AdapterCleanup> {
        self.serve_with_decision(
            stage_deadline,
            cleanup_deadline,
            Some(lease_expiry),
            |stage| {
                ProvisioningConsent::ask_interactively(
                    &stage.binding,
                    stage.deadline.into_std(),
                    || stage.check_current().is_ok(),
                )
            },
        )
        .await
    }
    async fn serve_with_decision(
        &mut self,
        stage_deadline: Instant,
        cleanup_deadline: Instant,
        lease_expiry: Option<u64>,
        decision: impl FnOnce(&WindowsAdapterStage) -> io::Result<Option<ProvisioningConsent>>,
    ) -> io::Result<AdapterCleanup> {
        if self.served || stage_deadline >= cleanup_deadline {
            return Err(invalid());
        }
        self.deadline = stage_deadline;
        self.served = true;
        let mut stage = CleanupOnExit(self);
        stage.run(decision, cleanup_deadline, lease_expiry).await
    }

    /// Retry exact local cleanup after cancellation, timeout, or loss of the Provider.
    /// The native slot remains parked on uncertainty. This cannot send a wire receipt.
    pub fn retry_adapter_cleanup(&mut self) -> AdapterCleanup {
        if let Some(cleanup) = &self.activation_cleanup {
            if !self.activation_disabling {
                let _ = AdapterOwner::park_ipv4_activation(cleanup);
                return AdapterCleanup::Pending;
            }
            return activation::retry(cleanup, self.activation_dns.as_mut(), &self.binding);
        }
        retry_adapter_cleanup(&self.binding, self.receipt)
    }

    fn check_current(&self) -> io::Result<()> {
        window_open(self.deadline, &self.stopped)?;
        self.provider.revalidate()?;
        window_open(self.deadline, &self.stopped)
    }

    async fn receive(&mut self) -> io::Result<AdapterMessage> {
        self.check_current()?;
        let message = within_operation(self.deadline, self.stopped.clone(), async {
            read_adapter_message(&mut self.provider.channel()).await
        })
        .await?;
        self.check_current()?;
        Ok(message)
    }

    fn provision(
        &mut self,
        consent: &ProvisioningConsent,
    ) -> Result<AdapterReceipt, AdapterFailureBoundary> {
        let current = || self.check_current().is_ok();
        let installed = InstalledWintun::load_current_package(&self.binding, consent, current)
            .map_err(|error| match error {
                WintunLoadError::NotStarted(_) => AdapterFailureBoundary::BeforeInitialization,
                WintunLoadError::OriginalRetained(_)
                | WintunLoadError::InitializationUncertain(_) => {
                    AdapterFailureBoundary::InitializationUncertain
                }
            })?;
        let mut owner = installed.into_owner();
        let adapter = owner
            .provision(&self.binding, consent, current)
            .map_err(|_| AdapterFailureBoundary::AfterInitialization)?;
        Ok(AdapterReceipt {
            interface_luid: adapter.interface_luid(),
            interface_guid: adapter.interface_guid(),
        })
    }

    async fn publish_prepared(
        &mut self,
        adapter: AdapterReceipt,
        deadline: Instant,
        transmitted: &mut bool,
    ) -> io::Result<()> {
        let message = AdapterMessage::Prepared {
            binding: self.binding.clone(),
            adapter,
        };
        within_operation(deadline, self.stopped.clone(), async {
            write_adapter_message(&mut self.provider.channel(), &message).await?;
            *transmitted = true;
            Ok(())
        })
        .await?;
        self.check_current()
    }

    async fn publish_cleanup(
        &mut self,
        cleanup_deadline: Instant,
        failure: Option<AdapterFailureBoundary>,
        aligned_reader: bool,
    ) -> io::Result<AdapterCleanup> {
        let cleanup = self.retry_adapter_cleanup();
        let binding = self.binding.clone();
        let message = match (failure, cleanup) {
            (Some(boundary), _) => AdapterMessage::Failed {
                binding,
                boundary,
                cleanup,
            },
            (None, AdapterCleanup::Closed) => AdapterMessage::Closed {
                binding,
                adapter: self.receipt,
            },
            (None, AdapterCleanup::Pending) => AdapterMessage::CleanupPending {
                binding,
                adapter: self.receipt,
            },
        };
        self.provider.revalidate()?;
        if Instant::now() >= cleanup_deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let receipt_deadline =
            cleanup_deadline.min(Instant::now() + std::time::Duration::from_secs(10));
        timeout_at(receipt_deadline, async {
            write_adapter_message(&mut self.provider.channel(), &message).await
        })
        .await
        .map_err(|_| io::ErrorKind::TimedOut)??;
        if aligned_reader {
            let binding = &self.binding;
            let receipt = self.receipt;
            let ack = timeout_at(receipt_deadline, async {
                let mut channel = self.provider.channel();
                let first = read_adapter_message(&mut channel).await?;
                // A Close may cross an unsolicited terminal on the original pipe.
                // Consume only the matching original Close before its ACK.
                if matches!(&first, AdapterMessage::Close { binding: b, adapter }
                    if b == binding && *adapter == receipt)
                {
                    read_adapter_message(&mut channel).await
                } else {
                    Ok(first)
                }
            })
            .await
            .map_err(|_| io::ErrorKind::TimedOut)??;
            if !matches!(ack, AdapterMessage::TerminalAck { binding, adapter }
                if binding == self.binding && adapter == self.receipt)
            {
                return Err(invalid());
            }
            self.provider.revalidate()?;
            if cleanup == AdapterCleanup::Pending {
                let (pipe, check) = self.provider.control_parts()?;
                let (mut read, mut write) = tokio::io::split(pipe);
                recover_helper_cleanup(
                    &mut read,
                    &mut write,
                    &self.binding,
                    self.receipt,
                    check,
                    || retry_adapter_cleanup(&self.binding, self.receipt),
                )
                .await?;
                return Ok(AdapterCleanup::Closed);
            }
        } else {
            // A cancelled frame read cannot be reused for the ACK or recovery.
            sleep_until(cleanup_deadline).await;
            return Err(invalid());
        }
        Ok(cleanup)
    }
}

fn retry_adapter_cleanup(
    binding: &LeaseBinding,
    published: Option<AdapterReceipt>,
) -> AdapterCleanup {
    let SetupRetirement::Verified(proof) = AdapterOwner::retire_adapter_setup(binding) else {
        return AdapterCleanup::Pending;
    };
    if proof.binding() != binding
        || !published.is_none_or(|receipt| {
            proof.published_adapter().is_some_and(|adapter| {
                adapter.interface_luid() == receipt.interface_luid
                    && adapter.interface_guid() == receipt.interface_guid
            })
        })
    {
        return AdapterCleanup::Pending;
    }
    AdapterCleanup::Closed
}

struct CleanupOnExit<'a>(&'a mut WindowsAdapterStage);

impl CleanupOnExit<'_> {
    async fn run(
        &mut self,
        decision: impl FnOnce(&WindowsAdapterStage) -> io::Result<Option<ProvisioningConsent>>,
        cleanup_deadline: Instant,
        lease_expiry: Option<u64>,
    ) -> io::Result<AdapterCleanup> {
        let stage = &mut *self.0;
        let mut activation_request = None;
        let address_configuration = match stage.receive().await {
            Ok(AdapterMessage::Prepare { binding }) if binding == stage.binding => None,
            Ok(AdapterMessage::PrepareIpv4DnsRecovery { binding, profile })
                if binding == stage.binding =>
            {
                return activation::recover_dns_only(stage, &profile).await;
            }
            Ok(AdapterMessage::PrepareIpv4Activation {
                binding,
                configuration,
                sample,
                profile,
            }) if binding == stage.binding => {
                let expires = lease_expiry.ok_or_else(invalid)?;
                addresses::validate_live_configuration(&stage.binding, &configuration, expires)?;
                let profile_path = match activation::probe(stage, &configuration, &profile)? {
                    activation::Probe::Available(path) => path,
                    activation::Probe::Unavailable(reason) => {
                        return activation::reject_unavailable(stage, reason).await;
                    }
                };
                stage.check_current()?;
                let can_attempt = AdapterMessage::Ipv4ActivationCanAttempt { binding };
                within_operation(stage.deadline, stage.stopped.clone(), async {
                    write_adapter_message(&mut stage.provider.channel(), &can_attempt).await
                })
                .await?;
                activation_request = Some((configuration, expires, sample, profile_path, profile));
                None
            }
            Ok(AdapterMessage::PrepareAddressSetup {
                binding,
                configuration,
            }) if binding == stage.binding => {
                let expires = lease_expiry.ok_or_else(invalid)?;
                addresses::validate_live_configuration(&stage.binding, &configuration, expires)?;
                Some((configuration, expires, false))
            }
            Ok(AdapterMessage::PrepareForwardingSetup {
                binding,
                configuration,
            }) if binding == stage.binding => {
                let expires = lease_expiry.ok_or_else(invalid)?;
                addresses::validate_live_configuration(&stage.binding, &configuration, expires)?;
                Some((configuration, expires, true))
            }
            Ok(AdapterMessage::Close {
                binding,
                adapter: None,
            }) if binding == stage.binding => {
                return stage.publish_cleanup(cleanup_deadline, None, true).await;
            }
            Err(error) if window_closed(&error) => {
                return stage
                    .publish_cleanup(
                        cleanup_deadline,
                        Some(AdapterFailureBoundary::BeforeInitialization),
                        false,
                    )
                    .await;
            }
            Err(error) => return Err(error),
            _ => return Err(invalid()),
        };
        let consent = match decision(stage) {
            Ok(Some(consent)) => consent,
            Ok(None) | Err(_) => {
                return stage
                    .publish_cleanup(
                        cleanup_deadline,
                        Some(AdapterFailureBoundary::BeforeInitialization),
                        true,
                    )
                    .await;
            }
        };
        let commit_deadline = stage.deadline.min(Instant::from_std(consent.deadline()));
        stage.check_current()?;
        let commit = within_operation(commit_deadline, stage.stopped.clone(), async {
            write_adapter_message(
                &mut stage.provider.channel(),
                &AdapterMessage::LocalConsent {
                    binding: stage.binding.clone(),
                },
            )
            .await?;
            read_adapter_message(&mut stage.provider.channel()).await
        })
        .await;
        match commit {
            Ok(AdapterMessage::CommitProvisioning { binding }) if binding == stage.binding => {}
            Ok(AdapterMessage::Close {
                binding,
                adapter: None,
            }) if binding == stage.binding => {
                return stage.publish_cleanup(cleanup_deadline, None, true).await;
            }
            _ => {
                return stage
                    .publish_cleanup(
                        cleanup_deadline,
                        Some(AdapterFailureBoundary::BeforeInitialization),
                        false,
                    )
                    .await;
            }
        }
        stage.check_current()?;
        let adapter = match stage.provision(&consent) {
            Ok(adapter) => adapter,
            Err(boundary) => {
                return stage
                    .publish_cleanup(cleanup_deadline, Some(boundary), true)
                    .await;
            }
        };
        let prepare_deadline = stage.deadline.min(Instant::from_std(consent.deadline()));
        if let Err(error) = stage
            .check_current()
            .and_then(|()| window_open(prepare_deadline, &stage.stopped))
        {
            if window_closed(&error) {
                return stage
                    .publish_cleanup(
                        cleanup_deadline,
                        Some(AdapterFailureBoundary::AfterInitialization),
                        true,
                    )
                    .await;
            }
            return Err(error);
        }
        stage.receipt = Some(adapter);
        let mut transmitted = false;
        if let Err(error) = stage
            .publish_prepared(adapter, prepare_deadline, &mut transmitted)
            .await
        {
            if transmitted && window_closed(&error) {
                return stage.publish_cleanup(cleanup_deadline, None, true).await;
            }
            return Err(error);
        }
        if let Some((configuration, expiry, sample, profile_path, profile)) = activation_request {
            return activation::serve(
                stage,
                adapter,
                &configuration,
                expiry,
                sample,
                profile_path,
                profile,
                cleanup_deadline,
            )
            .await;
        }
        if let Some((configuration, expiry, forwarding_requested)) = address_configuration {
            match addresses::prepare(
                stage,
                adapter,
                &configuration,
                expiry,
                forwarding_requested,
                cleanup_deadline,
            )
            .await?
            {
                addresses::Next::WaitAdapterClose => {}
                addresses::Next::CloseNow => {
                    // Local review can outlast the lease. This renewed bound is
                    // for the already-aligned terminal receipt only.
                    let receipt_deadline =
                        cleanup_deadline.max(Instant::now() + std::time::Duration::from_secs(10));
                    return stage.publish_cleanup(receipt_deadline, None, true).await;
                }
                addresses::Next::Completed(cleanup) => return Ok(cleanup),
            }
        }
        let binding = &stage.binding;
        let mut stopped = stage.stopped.clone();
        let admission_deadline = stage.deadline;
        let (pipe, check) = stage.provider.control_parts()?;
        let (mut read, mut write) = tokio::io::split(pipe);
        let expired_or_stopped = async {
            tokio::select! {
                _ = stopped.wait_for(|value| *value) => {},
                _ = sleep_until(admission_deadline) => {},
            }
        };
        close_prepared_helper_adapter(
            &mut read,
            &mut write,
            binding,
            adapter,
            expired_or_stopped,
            cleanup_deadline,
            check,
            || retry_adapter_cleanup(binding, Some(adapter)),
        )
        .await
    }
}

fn window_closed(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::TimedOut
    )
}

impl Drop for CleanupOnExit<'_> {
    fn drop(&mut self) {
        // Partial wire I/O retires the exchange, without dropping native ownership.
        let _ = self.0.retry_adapter_cleanup();
    }
}
