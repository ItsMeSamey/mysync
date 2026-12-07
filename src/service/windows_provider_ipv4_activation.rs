//! Provider state for the explicitly authorized IPv4 activation on one helper.
use super::super::windows_adapter_first_write::{FirstCommandWriter, while_live};
use centeral_sdk::{underlay::LeaseBinding, vpn::ClientConfiguration};
use centeral_vpn::windows_adapter_protocol::{
    AdapterMessage as Frame, AdapterReceipt, AddressDecisionOutcome, Ipv4ActivationOutcome,
    read_adapter_message, write_adapter_message,
};
use std::{
    future::Future,
    io,
    net::Ipv4Addr,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::watch,
    time::Instant,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowsIpv4ActivationStatus {
    AwaitingLocalDecision,
    Unavailable,
    CleanupNeeded,
    DnsJournalInaccessible,
    Declined,
    OriginalProtected,
    EffectiveIpv4 {
        source: Ipv4Addr,
        sample: Ipv4Addr,
        effective_metric: u32,
    },
    SuspensionPending,
    SuspensionIncomplete,
    SuspendedRetained,
    Closing,
    Failed,
    Closed,
}

pub(super) struct Activation {
    pub(super) status: watch::Sender<WindowsIpv4ActivationStatus>,
    pub(super) packets_stopped: watch::Sender<bool>,
    pub(super) explicit_close: watch::Sender<bool>,
    pub(super) commit_entered: AtomicBool,
    pub(super) terminal_confirmed: AtomicBool,
}

impl Default for Activation {
    fn default() -> Self {
        Self {
            status: watch::channel(WindowsIpv4ActivationStatus::AwaitingLocalDecision).0,
            packets_stopped: watch::channel(false).0,
            explicit_close: watch::channel(false).0,
            commit_entered: AtomicBool::new(false),
            terminal_confirmed: AtomicBool::new(false),
        }
    }
}

pub(super) fn expiry(configuration: &ClientConfiguration) -> io::Result<Instant> {
    let left = configuration.expires_at_unix_seconds.saturating_sub(
        std::time::UNIX_EPOCH
            .elapsed()
            .map_err(io::Error::other)?
            .as_secs(),
    );
    if left == 0 || left > 3600 {
        return Err(invalid());
    }
    Ok(Instant::now() + Duration::from_secs(left))
}

pub(super) fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "original IPv4 activation evidence is unverified",
    )
}

pub(super) async fn send_control(
    wr: &mut (impl AsyncWrite + Unpin),
    frame: &Frame,
    peer: &impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    peer()?;
    tokio::time::timeout(Duration::from_secs(10), write_adapter_message(wr, frame))
        .await
        .map_err(|_| io::ErrorKind::TimedOut)??;
    Ok(())
}

/// Before Commit the only native effect is the setup adapter (and the
/// Provider's separately owned reversible original socket reservation).
pub(super) async fn start(
    rd: &mut (impl AsyncRead + Unpin),
    wr: &mut (impl AsyncWrite + Unpin),
    binding: &LeaseBinding,
    adapter: AdapterReceipt,
    stop: &watch::Receiver<bool>,
    deadline: Instant,
    owner: &Activation,
    peer: &(impl Fn() -> io::Result<()> + Sync),
    authorize: &(impl Fn() -> io::Result<()> + Sync),
    prepare_original: impl Future<Output = io::Result<()>>,
) -> io::Result<Option<Frame>> {
    let mut closing = owner.explicit_close.subscribe();
    let mut loss = stop.clone();
    // Once Prepared has been published, never cancel the only aligned reader
    // because a dialog is still open or Stop crosses the helper's decision.
    let (decision, withdrew) = {
        let reading = read_adapter_message(rd);
        tokio::pin!(reading);
        tokio::select! { biased;
            outcome = &mut reading => (outcome?, false),
            _ = async { tokio::select! {
                _ = closing.wait_for(|value| *value) => {},
                _ = loss.wait_for(|value| *value) => {},
                _ = tokio::time::sleep_until(deadline) => {},
            }} => {
                send_control(wr, &Frame::Close { binding: binding.clone(), adapter: Some(adapter) }, peer).await?;
                (reading.await?, true)
            }
        }
    };
    peer()?;
    let decision = match decision {
        Frame::Ipv4ActivationDecision {
            binding: b,
            adapter: a,
            decision,
        } if b == *binding && a == adapter => decision,
        terminal @ (Frame::Closed { .. } | Frame::CleanupPending { .. }) => {
            return Ok(Some(terminal));
        }
        _ => return Err(invalid()),
    };
    if decision != AddressDecisionOutcome::Approved || withdrew {
        owner
            .status
            .send_replace(if decision == AddressDecisionOutcome::Declined {
                WindowsIpv4ActivationStatus::Declined
            } else {
                WindowsIpv4ActivationStatus::Failed
            });
        if !withdrew && decision == AddressDecisionOutcome::Approved {
            send_control(
                wr,
                &Frame::Close {
                    binding: binding.clone(),
                    adapter: Some(adapter),
                },
                peer,
            )
            .await?;
        }
        return Ok(Some(read_adapter_message(rd).await?));
    }
    let current = || {
        if *owner.explicit_close.borrow() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        peer()?;
        authorize()
    };
    if let Err(error) = while_live(deadline, stop.clone(), prepare_original)
        .await
        .and_then(|()| current())
    {
        owner
            .status
            .send_replace(WindowsIpv4ActivationStatus::Failed);
        let terminal = Frame::Close {
            binding: binding.clone(),
            adapter: Some(adapter),
        };
        send_control(wr, &terminal, peer).await.map_err(|_| error)?;
        return Ok(Some(read_adapter_message(rd).await?));
    }
    owner
        .status
        .send_replace(WindowsIpv4ActivationStatus::OriginalProtected);
    let submitted = || owner.commit_entered.store(true, Ordering::Release);
    let mut guarded = FirstCommandWriter {
        stream: wr,
        stop: stop.clone(),
        deadline,
        attempted: false,
        before_poll: &current,
        on_submit: &submitted,
    };
    let frame = Frame::CommitIpv4Activation {
        binding: binding.clone(),
        adapter,
    };
    if let Err(error) = while_live(
        deadline,
        stop.clone(),
        write_adapter_message(&mut guarded, &frame),
    )
    .await
    {
        let attempted = guarded.attempted;
        drop(guarded);
        if attempted {
            return Err(error);
        }
        send_control(
            wr,
            &Frame::Close {
                binding: binding.clone(),
                adapter: Some(adapter),
            },
            peer,
        )
        .await?;
        return Ok(Some(read_adapter_message(rd).await?));
    }
    Ok(None)
}

pub(super) fn observe(
    receipt: Frame,
    binding: &LeaseBinding,
    adapter: AdapterReceipt,
    config: &ClientConfiguration,
    sample: Ipv4Addr,
) -> io::Result<WindowsIpv4ActivationStatus> {
    let Frame::Ipv4ActivationReported {
        binding: b,
        adapter: a,
        outcome,
    } = receipt
    else {
        return Err(invalid());
    };
    if b != *binding || a != adapter {
        return Err(invalid());
    }
    match outcome {
        Ipv4ActivationOutcome::Observed {
            source,
            sample: observed,
            effective_metric,
            dns_policy,
        } if source == config.network.ipv4
            && observed == sample
            && dns_policy == config.dns_policy =>
        {
            Ok(WindowsIpv4ActivationStatus::EffectiveIpv4 {
                source,
                sample,
                effective_metric,
            })
        }
        Ipv4ActivationOutcome::Failed => Ok(WindowsIpv4ActivationStatus::Failed),
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::SessionOperationId;
    use std::num::NonZeroU64;

    fn binding() -> LeaseBinding {
        LeaseBinding {
            provider_instance_id: "original".into(),
            provider_generation: 1,
            account_id: "local".into(),
            session_id: "session".into(),
            owner_app_id: "app".into(),
            peer_account_id: "remote".into(),
            peer_id: "peer".into(),
            operation_id: SessionOperationId {
                namespace: "0123456789abcdef0123456789abcdef".into(),
                sequence: 1,
            },
            lease_id: "lease".into(),
            underlay_epoch: 1,
            config_digest: "ab".repeat(32),
        }
    }

    #[tokio::test]
    async fn no_activation_commit_without_successful_original_transport_protection() {
        let binding = binding();
        let adapter = AdapterReceipt {
            interface_luid: NonZeroU64::new(17).unwrap(),
            interface_guid: [3; 16],
        };
        let (provider, helper) = tokio::io::duplex(8192);
        let (mut rd, mut wr) = tokio::io::split(provider);
        let (mut helper_read, mut helper_write) = tokio::io::split(helper);
        let (_stop, stopped) = watch::channel(false);
        let owner = Activation::default();
        let candidate = async {
            write_adapter_message(
                &mut helper_write,
                &Frame::Ipv4ActivationDecision {
                    binding: binding.clone(),
                    adapter,
                    decision: AddressDecisionOutcome::Approved,
                },
            )
            .await
            .unwrap();
            assert!(
                matches!(read_adapter_message(&mut helper_read).await.unwrap(),
                Frame::Close{binding:b,adapter:Some(a)} if b==binding&&a==adapter)
            );
            write_adapter_message(
                &mut helper_write,
                &Frame::Closed {
                    binding: binding.clone(),
                    adapter: Some(adapter),
                },
            )
            .await
            .unwrap();
        };
        let provider = start(
            &mut rd,
            &mut wr,
            &binding,
            adapter,
            &stopped,
            Instant::now() + Duration::from_secs(2),
            &owner,
            &|| Ok(()),
            &|| Ok(()),
            async { Err(io::ErrorKind::PermissionDenied.into()) },
        );
        let (outcome, ()) = tokio::join!(provider, candidate);
        assert!(matches!(outcome.unwrap(), Some(Frame::Closed { .. })));
        assert!(!owner.commit_entered.load(Ordering::Acquire));
        assert_eq!(*owner.status.borrow(), WindowsIpv4ActivationStatus::Failed);
    }
}
