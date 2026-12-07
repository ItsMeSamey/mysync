//! Adapter-only control on the original Windows helper attachment.
use centeral_sdk::{
    underlay::{LeaseBinding, wire::MAX_CONTROL_BYTES},
    vpn::{ClientConfiguration, ClientDnsPolicy},
};
use serde::{Deserialize, Serialize};
use std::{io, net::Ipv4Addr, num::NonZeroU64};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[path = "windows_forward_wire.rs"]
pub mod windows_forward_wire;

const MAGIC: [u8; 6] = *b"CVWA\x01\x00";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdapterReceipt {
    pub interface_luid: NonZeroU64,
    /// Canonical GUID bytes in network order.
    pub interface_guid: [u8; 16],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterFailureBoundary {
    BeforeInitialization,
    InitializationUncertain,
    AfterInitialization,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterCleanup {
    Closed,
    Pending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddressSetupOutcome {
    AddressesPreferred,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddressDecisionOutcome {
    Approved,
    Declined,
    Failed,
}

/// Original address setup observation only. This is independent of cleanup
/// and does not authorize traffic.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AddressSetupStatus {
    #[default]
    NotRequested,
    AwaitingLocalDecision,
    Declined,
    AddressesPreferred,
    AwaitingAddressObservation,
    Failed,
    Interrupted,
}

/// No DNS policy currently has a verified Windows owner for activation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ipv4ActivationUnavailableReason {
    DnsPolicyUnavailable,
    DnsRecoveryRequired,
    DnsJournalInaccessible,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ipv4DnsRecoveryOutcome {
    Reconciled,
    Declined,
    Pending,
}

/// Profile owner pinned by the original Provider's normal runtime and verified
/// by handle in the helper before the DNS journal is opened.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ipv4ActivationProfile {
    pub path: Vec<u16>,
    pub volume_serial: u64,
    pub file_id: [u8; 16],
    pub user_sid: Vec<u8>,
}

pub const MAX_ACTIVATION_PROFILE_UTF16: usize = 384;

impl Ipv4ActivationProfile {
    fn is_valid(&self) -> bool {
        !self.path.is_empty()
            && self.path.len() <= MAX_ACTIVATION_PROFILE_UTF16
            && !self.path.contains(&0)
            && self.file_id != [0; 16]
            && (8..=68).contains(&self.user_sid.len())
    }
}

/// A scoped native observation. It authorizes neither VPN Ready nor packet flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Ipv4ActivationOutcome {
    Observed {
        source: Ipv4Addr,
        sample: Ipv4Addr,
        effective_metric: u32,
        dns_policy: ClientDnsPolicy,
    },
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AdapterMessage {
    Prepare {
        binding: LeaseBinding,
    },
    PrepareAddressSetup {
        binding: LeaseBinding,
        configuration: ClientConfiguration,
    },
    PrepareForwardingSetup {
        binding: LeaseBinding,
        configuration: ClientConfiguration,
    },
    PrepareIpv4Activation {
        binding: LeaseBinding,
        configuration: ClientConfiguration,
        sample: Ipv4Addr,
        profile: Ipv4ActivationProfile,
    },
    Ipv4ActivationCanAttempt {
        binding: LeaseBinding,
    },
    PrepareIpv4DnsRecovery {
        binding: LeaseBinding,
        profile: Ipv4ActivationProfile,
    },
    Ipv4DnsRecoveryReported {
        binding: LeaseBinding,
        outcome: Ipv4DnsRecoveryOutcome,
    },
    Ipv4ActivationUnavailable {
        binding: LeaseBinding,
        reason: Ipv4ActivationUnavailableReason,
    },
    Ipv4ActivationDecision {
        binding: LeaseBinding,
        adapter: AdapterReceipt,
        decision: AddressDecisionOutcome,
    },
    CommitIpv4Activation {
        binding: LeaseBinding,
        adapter: AdapterReceipt,
    },
    Ipv4ActivationReported {
        binding: LeaseBinding,
        adapter: AdapterReceipt,
        outcome: Ipv4ActivationOutcome,
    },
    Ipv4ActivationClosed {
        binding: LeaseBinding,
        adapter: AdapterReceipt,
    },
    SuspendIpv4Activation {
        binding: LeaseBinding,
        adapter: AdapterReceipt,
    },
    Ipv4ActivationSuspended {
        binding: LeaseBinding,
        adapter: AdapterReceipt,
    },
    Ipv4ActivationSuspensionIncomplete {
        binding: LeaseBinding,
        adapter: AdapterReceipt,
    },
    AddressDecision {
        binding: LeaseBinding,
        adapter: AdapterReceipt,
        decision: AddressDecisionOutcome,
    },
    CommitAddresses {
        binding: LeaseBinding,
        adapter: AdapterReceipt,
    },
    StartForwarding {
        binding: LeaseBinding,
        adapter: AdapterReceipt,
    },
    ForwardingStarted {
        binding: LeaseBinding,
        adapter: AdapterReceipt,
    },
    ForwardingDeclined {
        binding: LeaseBinding,
        adapter: AdapterReceipt,
    },
    AddressesReported {
        binding: LeaseBinding,
        adapter: AdapterReceipt,
        outcome: AddressSetupOutcome,
    },
    LocalConsent {
        binding: LeaseBinding,
    },
    CommitProvisioning {
        binding: LeaseBinding,
    },
    Prepared {
        binding: LeaseBinding,
        adapter: AdapterReceipt,
    },
    Close {
        binding: LeaseBinding,
        adapter: Option<AdapterReceipt>,
    },
    Closed {
        binding: LeaseBinding,
        adapter: Option<AdapterReceipt>,
    },
    CleanupPending {
        binding: LeaseBinding,
        adapter: Option<AdapterReceipt>,
    },
    TerminalAck {
        binding: LeaseBinding,
        adapter: Option<AdapterReceipt>,
    },
    FinalCleanupAck {
        binding: LeaseBinding,
        adapter: Option<AdapterReceipt>,
    },
    Failed {
        binding: LeaseBinding,
        boundary: AdapterFailureBoundary,
        cleanup: AdapterCleanup,
    },
}

impl AdapterMessage {
    fn is_valid(&self) -> bool {
        let (binding, receipt) = match self {
            Self::Prepare { binding }
            | Self::LocalConsent { binding }
            | Self::CommitProvisioning { binding }
            | Self::Failed { binding, .. } => (binding, None),
            Self::Ipv4ActivationUnavailable { binding, .. }
            | Self::Ipv4ActivationCanAttempt { binding }
            | Self::Ipv4DnsRecoveryReported { binding, .. } => (binding, None),
            Self::PrepareIpv4DnsRecovery { binding, profile } => {
                if !profile.is_valid() {
                    return false;
                }
                (binding, None)
            }
            Self::PrepareIpv4Activation {
                binding,
                configuration,
                sample,
                profile,
            } => {
                if !profile.is_valid()
                    || configuration.network.ipv6.is_some()
                    || configuration.digest().ok().as_deref()
                        != Some(binding.config_digest.as_str())
                    || !valid_activation_sample(*sample, configuration.network.ipv4)
                {
                    return false;
                }
                (binding, None)
            }
            Self::Ipv4ActivationReported {
                binding,
                adapter,
                outcome,
            } => {
                if let Ipv4ActivationOutcome::Observed {
                    source,
                    sample,
                    effective_metric,
                    ..
                } = outcome
                    && (!valid_activation_sample(*sample, *source) || *effective_metric == 0)
                {
                    return false;
                }
                (binding, Some(adapter))
            }
            Self::PrepareAddressSetup {
                binding,
                configuration,
            }
            | Self::PrepareForwardingSetup {
                binding,
                configuration,
            } => {
                if configuration.digest().ok().as_deref() != Some(binding.config_digest.as_str()) {
                    return false;
                }
                (binding, None)
            }
            Self::Ipv4ActivationDecision {
                binding, adapter, ..
            }
            | Self::CommitIpv4Activation { binding, adapter }
            | Self::Ipv4ActivationClosed { binding, adapter }
            | Self::SuspendIpv4Activation { binding, adapter }
            | Self::Ipv4ActivationSuspended { binding, adapter }
            | Self::Ipv4ActivationSuspensionIncomplete { binding, adapter }
            | Self::Prepared { binding, adapter }
            | Self::AddressDecision {
                binding, adapter, ..
            }
            | Self::CommitAddresses { binding, adapter }
            | Self::StartForwarding { binding, adapter }
            | Self::ForwardingStarted { binding, adapter }
            | Self::ForwardingDeclined { binding, adapter }
            | Self::AddressesReported {
                binding, adapter, ..
            } => (binding, Some(adapter)),
            Self::Close { binding, adapter }
            | Self::Closed { binding, adapter }
            | Self::CleanupPending { binding, adapter }
            | Self::TerminalAck { binding, adapter }
            | Self::FinalCleanupAck { binding, adapter } => (binding, adapter.as_ref()),
        };
        binding.is_valid() && receipt.is_none_or(|adapter| adapter.interface_guid != [0; 16])
    }
}

#[cfg(windows)]
pub(crate) async fn recover_ipv4_activation_cleanup(
    read: &mut (impl AsyncRead + Unpin),
    write: &mut (impl AsyncWrite + Unpin),
    binding: &LeaseBinding,
    adapter: AdapterReceipt,
    check_peer: impl Fn() -> io::Result<()>,
    retry_cleanup: impl FnMut() -> AdapterCleanup,
) -> io::Result<()> {
    retry_helper_cleanup_with_final(
        read,
        write,
        binding,
        Some(adapter),
        check_peer,
        retry_cleanup,
        CLEANUP_RETRY_START,
        AdapterMessage::Ipv4ActivationClosed {
            binding: binding.clone(),
            adapter,
        },
    )
    .await
}

fn valid_activation_sample(sample: Ipv4Addr, source: Ipv4Addr) -> bool {
    !sample.is_unspecified()
        && !sample.is_loopback()
        && !sample.is_multicast()
        && !sample.is_broadcast()
        && sample != source
}

fn bad_message() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid Windows adapter control message",
    )
}

/// Cancelling a partial frame retires this control exchange. The original helper
/// lifecycle keeps its native cleanup independently of this stream.
pub async fn read_adapter_message(
    stream: &mut (impl AsyncRead + Unpin),
) -> io::Result<AdapterMessage> {
    let mut header = [0; 8];
    stream.read_exact(&mut header).await?;
    let len = usize::from(u16::from_be_bytes([header[6], header[7]]));
    if header[..6] != MAGIC || !(1..=MAX_CONTROL_BYTES).contains(&len) {
        return Err(bad_message());
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).await?;
    let message: AdapterMessage = serde_json::from_slice(&bytes).map_err(|_| bad_message())?;
    if !message.is_valid() {
        return Err(bad_message());
    }
    Ok(message)
}

pub async fn write_adapter_message(
    stream: &mut (impl AsyncWrite + Unpin),
    message: &AdapterMessage,
) -> io::Result<()> {
    if !message.is_valid() {
        return Err(bad_message());
    }
    let bytes = serde_json::to_vec(message).map_err(|_| bad_message())?;
    if !(1..=MAX_CONTROL_BYTES).contains(&bytes.len()) {
        return Err(bad_message());
    }
    let len = (bytes.len() as u16).to_be_bytes();
    let mut frame = Vec::with_capacity(8 + bytes.len());
    frame.extend(MAGIC);
    frame.extend(len);
    frame.extend(bytes);
    stream.write_all(&frame).await?;
    stream.flush().await
}

const CLEANUP_RETRY_START: std::time::Duration = std::time::Duration::from_secs(2);
const CLEANUP_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(60);
const FINAL_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Continue on the original authenticated stream after the first Pending ACK.
/// A broken read or final ACK write leaves the Provider's operation in debt.
pub async fn recover_provider_cleanup(
    read: &mut (impl AsyncRead + Unpin),
    write: &mut (impl AsyncWrite + Unpin),
    binding: &LeaseBinding,
    adapter: Option<AdapterReceipt>,
    check_peer: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    let frame = read_adapter_message(read).await?;
    check_peer()?;
    if !matches!(frame, AdapterMessage::Closed { binding: b, adapter: a }
        if &b == binding && a == adapter)
    {
        return Err(bad_message());
    }
    let ack = AdapterMessage::FinalCleanupAck {
        binding: binding.clone(),
        adapter,
    };
    tokio::time::timeout(FINAL_ACK_TIMEOUT, write_adapter_message(write, &ack))
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
}

/// The original helper keeps checking its retained native owner after Pending
/// was acknowledged. This cleanup-only exchange has no admission or lease gate.
pub async fn recover_helper_cleanup(
    read: &mut (impl AsyncRead + Unpin),
    write: &mut (impl AsyncWrite + Unpin),
    binding: &LeaseBinding,
    adapter: Option<AdapterReceipt>,
    check_peer: impl Fn() -> io::Result<()>,
    retry_cleanup: impl FnMut() -> AdapterCleanup,
) -> io::Result<()> {
    retry_helper_cleanup(
        read,
        write,
        binding,
        adapter,
        check_peer,
        retry_cleanup,
        CLEANUP_RETRY_START,
    )
    .await
}

async fn retry_helper_cleanup(
    read: &mut (impl AsyncRead + Unpin),
    write: &mut (impl AsyncWrite + Unpin),
    binding: &LeaseBinding,
    adapter: Option<AdapterReceipt>,
    check_peer: impl Fn() -> io::Result<()>,
    retry_cleanup: impl FnMut() -> AdapterCleanup,
    interval: std::time::Duration,
) -> io::Result<()> {
    retry_helper_cleanup_with_final(
        read,
        write,
        binding,
        adapter,
        check_peer,
        retry_cleanup,
        interval,
        AdapterMessage::Closed {
            binding: binding.clone(),
            adapter,
        },
    )
    .await
}

async fn retry_helper_cleanup_with_final(
    read: &mut (impl AsyncRead + Unpin),
    write: &mut (impl AsyncWrite + Unpin),
    binding: &LeaseBinding,
    adapter: Option<AdapterReceipt>,
    check_peer: impl Fn() -> io::Result<()>,
    mut retry_cleanup: impl FnMut() -> AdapterCleanup,
    mut interval: std::time::Duration,
    final_frame: AdapterMessage,
) -> io::Result<()> {
    // Keep one reader alive across retries and the final write. If the pipe is
    // lost or sends an unsolicited complete frame, no final receipt is made.
    let ack = read_adapter_message(read);
    tokio::pin!(ack);
    loop {
        tokio::select! { biased;
            frame = &mut ack => return Err(frame.err().unwrap_or_else(bad_message)),
            _ = tokio::time::sleep(interval) => {
                check_peer()?;
                if retry_cleanup() == AdapterCleanup::Closed {
                    break;
                }
                interval = interval.saturating_mul(2).min(CLEANUP_RETRY_MAX);
            }
        }
    }
    check_peer()?;
    match tokio::time::timeout(FINAL_ACK_TIMEOUT, async {
        write_adapter_message(write, &final_frame).await?;
        ack.await
    })
    .await
    .map_err(|_| io::ErrorKind::TimedOut)??
    {
        // The Provider can finish shutdown once it has written this ACK. The
        // checked original stream, with exact binding and receipt, is the proof.
        AdapterMessage::FinalCleanupAck {
            binding: b,
            adapter: a,
        } if &b == binding && a == adapter => Ok(()),
        _ => Err(bad_message()),
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use centeral_sdk::protocol::SessionOperationId;
    use std::{cell::Cell, time::Duration};

    fn binding() -> LeaseBinding {
        LeaseBinding {
            provider_instance_id: "provider".into(),
            provider_generation: 2,
            account_id: "local".into(),
            session_id: "original-session".into(),
            owner_app_id: "vpn".into(),
            peer_account_id: "remote".into(),
            peer_id: "peer".into(),
            operation_id: SessionOperationId {
                namespace: "0123456789abcdef0123456789abcdef".into(),
                sequence: 3,
            },
            lease_id: "lease".into(),
            underlay_epoch: 4,
            config_digest: "ab".repeat(32),
        }
    }

    #[tokio::test]
    async fn activation_recovery_requires_distinct_exact_terminal_before_final_ack() {
        let binding = binding();
        let adapter = AdapterReceipt {
            interface_luid: NonZeroU64::new(41).unwrap(),
            interface_guid: [31; 16],
        };
        let terminal = AdapterMessage::Ipv4ActivationClosed {
            binding: binding.clone(),
            adapter,
        };
        for foreign in [false, true] {
            let (mut provider, helper) = tokio::io::duplex(256);
            let (mut read, mut write) = tokio::io::split(helper);
            let observe = async {
                assert_eq!(read_adapter_message(&mut provider).await.unwrap(), terminal);
                let receipt = if foreign {
                    AdapterReceipt {
                        interface_guid: [9; 16],
                        ..adapter
                    }
                } else {
                    adapter
                };
                write_adapter_message(
                    &mut provider,
                    &AdapterMessage::FinalCleanupAck {
                        binding: binding.clone(),
                        adapter: Some(receipt),
                    },
                )
                .await
                .unwrap();
            };
            let retire = retry_helper_cleanup_with_final(
                &mut read,
                &mut write,
                &binding,
                Some(adapter),
                || Ok(()),
                || AdapterCleanup::Closed,
                Duration::from_millis(1),
                terminal.clone(),
            );
            let ((), result) = tokio::join!(observe, retire);
            assert_eq!(result.is_ok(), !foreign);
        }
    }

    #[tokio::test]
    async fn pending_ack_keeps_original_duplex_for_late_native_close() {
        let binding = binding();
        let adapter = Some(AdapterReceipt {
            interface_luid: NonZeroU64::new(41).unwrap(),
            interface_guid: [31; 16],
        });
        let (mut provider, mut helper) = tokio::io::duplex(192);
        let retries = Cell::new(0);
        let provider_closed = Cell::new(false);
        let pending_seen = Cell::new(false);
        let provider = async {
            assert_eq!(
                read_adapter_message(&mut provider).await.unwrap(),
                AdapterMessage::CleanupPending {
                    binding: binding.clone(),
                    adapter
                }
            );
            write_adapter_message(
                &mut provider,
                &AdapterMessage::TerminalAck {
                    binding: binding.clone(),
                    adapter,
                },
            )
            .await
            .unwrap();
            pending_seen.set(true);
            let (mut read, mut write) = tokio::io::split(provider);
            recover_provider_cleanup(&mut read, &mut write, &binding, adapter, || Ok(()))
                .await
                .unwrap();
            provider_closed.set(true);
        };
        let helper = async {
            write_adapter_message(
                &mut helper,
                &AdapterMessage::CleanupPending {
                    binding: binding.clone(),
                    adapter,
                },
            )
            .await
            .unwrap();
            assert_eq!(
                read_adapter_message(&mut helper).await.unwrap(),
                AdapterMessage::TerminalAck {
                    binding: binding.clone(),
                    adapter
                }
            );
            let (mut read, mut write) = tokio::io::split(helper);
            retry_helper_cleanup(
                &mut read,
                &mut write,
                &binding,
                adapter,
                || Ok(()),
                || {
                    assert!(pending_seen.get());
                    assert!(!provider_closed.get());
                    retries.set(retries.get() + 1);
                    if retries.get() == 3 {
                        AdapterCleanup::Closed
                    } else {
                        AdapterCleanup::Pending
                    }
                },
                Duration::from_millis(1),
            )
            .await
            .unwrap();
        };
        tokio::join!(provider, helper);
        assert!(provider_closed.get());
        assert_eq!(retries.get(), 3);
    }

    #[tokio::test]
    async fn broken_pipe_or_wrong_guid_cannot_clear_original_debt() {
        let binding = binding();
        let exact = AdapterReceipt {
            interface_luid: NonZeroU64::new(41).unwrap(),
            interface_guid: [31; 16],
        };
        for foreign in [false, true] {
            let (provider, mut helper) = tokio::io::duplex(128);
            let (mut read, mut write) = tokio::io::split(provider);
            let verify =
                recover_provider_cleanup(&mut read, &mut write, &binding, Some(exact), || Ok(()));
            let end = async {
                if foreign {
                    let wrong = AdapterReceipt {
                        interface_guid: [7; 16],
                        ..exact
                    };
                    write_adapter_message(
                        &mut helper,
                        &AdapterMessage::Closed {
                            binding: binding.clone(),
                            adapter: Some(wrong),
                        },
                    )
                    .await
                    .unwrap();
                }
                drop(helper);
            };
            let (result, ()) = tokio::join!(verify, end);
            assert!(result.is_err());
        }
    }
    #[tokio::test]
    async fn valid_final_close_without_a_delivered_ack_retains_debt() {
        let binding = binding();
        let (provider, mut helper) = tokio::io::duplex(8192);
        let (mut read, mut write) = tokio::io::split(provider);
        write_adapter_message(
            &mut helper,
            &AdapterMessage::Closed {
                binding: binding.clone(),
                adapter: None,
            },
        )
        .await
        .unwrap();
        drop(helper);
        let result =
            recover_provider_cleanup(&mut read, &mut write, &binding, None, || Ok(())).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn expiry_preserves_a_partial_original_close_through_recovery() {
        let binding = binding();
        let adapter = AdapterReceipt {
            interface_luid: NonZeroU64::new(41).unwrap(),
            interface_guid: [31; 16],
        };
        let close = AdapterMessage::Close {
            binding: binding.clone(),
            adapter: Some(adapter),
        };
        let (mut encoder, mut capture) = tokio::io::duplex(8192);
        write_adapter_message(&mut encoder, &close).await.unwrap();
        drop(encoder);
        let mut bytes = Vec::new();
        capture.read_to_end(&mut bytes).await.unwrap();
        let (provider, helper) = tokio::io::duplex(256);
        let (mut provider_read, mut provider_write) = tokio::io::split(provider);
        let (mut helper_read, mut helper_write) = tokio::io::split(helper);
        let (expire, expired) = tokio::sync::oneshot::channel();
        let retries = Cell::new(0);
        let provider = async {
            // The biased helper read consumes this prefix before observing expiry.
            provider_write.write_all(&bytes[..5]).await.unwrap();
            expire.send(()).unwrap();
            assert_eq!(
                read_adapter_message(&mut provider_read).await.unwrap(),
                AdapterMessage::CleanupPending {
                    binding: binding.clone(),
                    adapter: Some(adapter)
                }
            );
            provider_write.write_all(&bytes[5..]).await.unwrap();
            write_adapter_message(
                &mut provider_write,
                &AdapterMessage::TerminalAck {
                    binding: binding.clone(),
                    adapter: Some(adapter),
                },
            )
            .await
            .unwrap();
            recover_provider_cleanup(
                &mut provider_read,
                &mut provider_write,
                &binding,
                Some(adapter),
                || Ok(()),
            )
            .await
            .unwrap();
        };
        let helper = close_prepared_helper_adapter(
            &mut helper_read,
            &mut helper_write,
            &binding,
            adapter,
            async {
                expired.await.unwrap();
            },
            tokio::time::Instant::now() + Duration::from_secs(10),
            || Ok(()),
            || {
                retries.set(retries.get() + 1);
                if retries.get() == 1 {
                    AdapterCleanup::Pending
                } else {
                    AdapterCleanup::Closed
                }
            },
        );
        let ((), outcome) = tokio::join!(provider, helper);
        assert_eq!(outcome.unwrap(), AdapterCleanup::Closed);
        assert_eq!(retries.get(), 2);
    }

    #[tokio::test]
    async fn tentative_address_polling_waits_for_original_close_without_a_ready_report() {
        let binding = binding();
        let adapter = AdapterReceipt {
            interface_luid: NonZeroU64::new(41).unwrap(),
            interface_guid: [31; 16],
        };
        let (provider, helper) = tokio::io::duplex(8192);
        let (mut provider_read, mut provider_write) = tokio::io::split(provider);
        let (mut helper_read, mut helper_write) = tokio::io::split(helper);
        let (polled, seen) = tokio::sync::oneshot::channel();
        let (mut notify, mut polls) = (Some(polled), 0);
        let provider = async {
            seen.await.unwrap();
            write_adapter_message(
                &mut provider_write,
                &AdapterMessage::Close {
                    binding: binding.clone(),
                    adapter: Some(adapter),
                },
            )
            .await
            .unwrap();
            assert_eq!(
                read_adapter_message(&mut provider_read).await.unwrap(),
                AdapterMessage::Closed {
                    binding: binding.clone(),
                    adapter: Some(adapter)
                }
            );
            write_adapter_message(
                &mut provider_write,
                &AdapterMessage::TerminalAck {
                    binding: binding.clone(),
                    adapter: Some(adapter),
                },
            )
            .await
            .unwrap();
        };
        let helper = drive_prepared_helper_adapter(
            &mut helper_read,
            &mut helper_write,
            &binding,
            adapter,
            std::future::pending(),
            tokio::time::Instant::now() + Duration::from_secs(5),
            || Ok(()),
            || AdapterCleanup::Closed,
            Some(|| {
                polls += 1;
                if polls == 2 {
                    notify.take().unwrap().send(()).unwrap();
                }
                AddressPoll::Pending
            }),
        );
        let ((), result) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(provider, helper)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap(), AdapterCleanup::Closed);
        assert_eq!(polls, 2);
    }
}

/// On the original prepared pipe, keep the same read across Stop or lease
/// expiry. It may already hold part of a crossing Close frame.
pub async fn close_prepared_helper_adapter(
    read: &mut (impl AsyncRead + Unpin),
    write: &mut (impl AsyncWrite + Unpin),
    binding: &LeaseBinding,
    adapter: AdapterReceipt,
    expired_or_stopped: impl std::future::Future<Output = ()>,
    cleanup_deadline: tokio::time::Instant,
    check_peer: impl Fn() -> io::Result<()>,
    retry_cleanup: impl FnMut() -> AdapterCleanup,
) -> io::Result<AdapterCleanup> {
    drive_prepared_helper_adapter(
        read,
        write,
        binding,
        adapter,
        expired_or_stopped,
        cleanup_deadline,
        check_peer,
        retry_cleanup,
        None::<fn() -> AddressPoll>,
    )
    .await
}

#[derive(Clone, Copy)]
pub(crate) enum AddressPoll {
    Pending,
    Report(AddressSetupOutcome),
    Stop,
}

pub(crate) async fn drive_prepared_helper_adapter(
    read: &mut (impl AsyncRead + Unpin),
    write: &mut (impl AsyncWrite + Unpin),
    binding: &LeaseBinding,
    adapter: AdapterReceipt,
    expired_or_stopped: impl std::future::Future<Output = ()>,
    cleanup_deadline: tokio::time::Instant,
    check_peer: impl Fn() -> io::Result<()>,
    retry_cleanup: impl FnMut() -> AdapterCleanup,
    poll_addresses: Option<impl FnMut() -> AddressPoll>,
) -> io::Result<AdapterCleanup> {
    drive_prepared_helper_with_packets(
        read,
        write,
        binding,
        adapter,
        expired_or_stopped,
        cleanup_deadline,
        check_peer,
        retry_cleanup,
        poll_addresses,
        None,
    )
    .await
}

pub(crate) async fn drive_prepared_helper_with_packets(
    read: &mut (impl AsyncRead + Unpin),
    write: &mut (impl AsyncWrite + Unpin),
    binding: &LeaseBinding,
    adapter: AdapterReceipt,
    expired_or_stopped: impl std::future::Future<Output = ()>,
    cleanup_deadline: tokio::time::Instant,
    check_peer: impl Fn() -> io::Result<()>,
    mut retry_cleanup: impl FnMut() -> AdapterCleanup,
    mut poll_addresses: Option<impl FnMut() -> AddressPoll>,
    mut forwarding: Option<(
        &ClientConfiguration,
        &mut dyn windows_forward_wire::PacketDevice,
        &dyn Fn() -> io::Result<()>,
    )>,
) -> io::Result<AdapterCleanup> {
    let adapter = Some(adapter);
    let original_close = |frame: &AdapterMessage| {
        matches!(frame, AdapterMessage::Close { binding: b, adapter: a }
            if b == binding && *a == adapter)
    };
    let mut addresses_preferred = false;
    let mut forwarding_used = false;
    let mut forwarding_seen = false;
    tokio::pin!(expired_or_stopped);
    loop {
        let mut start_forwarding = false;
        let (cleanup, crossing, reply_deadline) = {
            let command = read_adapter_message(read);
            tokio::pin!(command);
            let address_poll = tokio::time::sleep(std::time::Duration::ZERO);
            tokio::pin!(address_poll);
            let close_consumed = loop {
                tokio::select! { biased;
                    frame = &mut command => {
                        let frame=frame?;
                        if original_close(&frame) { break true; }
                        if matches!(frame, AdapterMessage::StartForwarding{binding:b,adapter:a}
                            if &b==binding&&Some(a)==adapter)
                            && addresses_preferred && !forwarding_seen && forwarding.is_some()
                        {
                            start_forwarding=true;
                            break false;
                        }
                        return Err(bad_message());
                    }
                    _ = &mut expired_or_stopped => break false,
                    _ = &mut address_poll, if poll_addresses.is_some() => {
                        check_peer()?;
                        let poll = poll_addresses.as_mut().ok_or_else(bad_message)?();
                        match poll {
                            // Windows can restart DAD on link transitions. Poll the
                            // exact owned rows at a fixed cadence until this lease ends.
                            AddressPoll::Pending => address_poll.as_mut().reset(
                                tokio::time::Instant::now() + std::time::Duration::from_millis(500)),
                            AddressPoll::Stop => break false,
                            AddressPoll::Report(outcome) => {
                                let report = AdapterMessage::AddressesReported {
                                    binding:binding.clone(), adapter:adapter.ok_or_else(bad_message)?, outcome,
                                };
                                let deadline = cleanup_deadline.min(tokio::time::Instant::now() + FINAL_ACK_TIMEOUT);
                                tokio::time::timeout_at(deadline, write_adapter_message(write, &report))
                                    .await.map_err(|_| io::ErrorKind::TimedOut)??;
                                poll_addresses = None;
                                addresses_preferred=outcome == AddressSetupOutcome::AddressesPreferred;
                                if outcome == AddressSetupOutcome::Failed { break false; }
                            }
                        }
                    }
                }
            };
            if start_forwarding {
                (AdapterCleanup::Pending, None, cleanup_deadline)
            } else {
                if forwarding_used {
                    return Err(bad_message());
                }
                check_peer()?;
                let cleanup = retry_cleanup();
                let reply_deadline =
                    cleanup_deadline.min(tokio::time::Instant::now() + FINAL_ACK_TIMEOUT);
                let message = match cleanup {
                    AdapterCleanup::Closed => AdapterMessage::Closed {
                        binding: binding.clone(),
                        adapter,
                    },
                    AdapterCleanup::Pending => AdapterMessage::CleanupPending {
                        binding: binding.clone(),
                        adapter,
                    },
                };
                tokio::time::timeout_at(reply_deadline, write_adapter_message(write, &message))
                    .await
                    .map_err(|_| io::ErrorKind::TimedOut)??;
                let crossing = if close_consumed {
                    None
                } else {
                    Some(
                        tokio::time::timeout_at(reply_deadline, command)
                            .await
                            .map_err(|_| io::ErrorKind::TimedOut)??,
                    )
                };
                (cleanup, crossing, reply_deadline)
            }
        };
        if start_forwarding {
            let (configuration, device, mark_entered) =
                forwarding.as_mut().ok_or_else(bad_message)?;
            let adapter = adapter.ok_or_else(bad_message)?;
            forwarding_seen = true;
            check_peer()?;
            if !device.has_forwarding_consent() || !device.active() {
                let denied = AdapterMessage::ForwardingDeclined {
                    binding: binding.clone(),
                    adapter,
                };
                tokio::time::timeout(
                    windows_forward_wire::IO_WAIT,
                    write_adapter_message(write, &denied),
                )
                .await
                .map_err(|_| io::ErrorKind::TimedOut)??;
                continue;
            }
            mark_entered()?;
            let ack = AdapterMessage::ForwardingStarted {
                binding: binding.clone(),
                adapter,
            };
            let sent = tokio::time::timeout(
                windows_forward_wire::IO_WAIT,
                write_adapter_message(write, &ack),
            )
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))
            .and_then(|value| value);
            if let Err(error) = sent {
                let _ = device.stop();
                return Err(error);
            }
            windows_forward_wire::serve_helper(
                read,
                write,
                configuration,
                &mut **device,
                &check_peer,
            )
            .await?;
            forwarding_used = true;
            continue;
        }
        let ack = match crossing {
            Some(frame) if !original_close(&frame) => frame,
            _ => tokio::time::timeout_at(reply_deadline, read_adapter_message(read))
                .await
                .map_err(|_| io::ErrorKind::TimedOut)??,
        };
        if !matches!(ack, AdapterMessage::TerminalAck { binding: b, adapter: a }
        if &b == binding && a == adapter)
        {
            return Err(bad_message());
        }
        check_peer()?;
        if cleanup == AdapterCleanup::Pending {
            recover_helper_cleanup(read, write, binding, adapter, check_peer, retry_cleanup)
                .await?;
        }
        return Ok(AdapterCleanup::Closed);
    }
}

#[path = "windows_address_configuration.rs"]
mod address_configuration;
#[cfg(windows)]
pub(crate) use address_configuration::{AddressPrompt, classify_address_prompt};
pub use address_configuration::{address_setup_collides, validate_address_configuration};
