//! The original Provider may authorize address work only after exact local consent.
use super::super::windows_adapter_first_write::{FirstCommandWriter, while_live};
use centeral_sdk::{underlay::LeaseBinding, vpn::ClientConfiguration};
use centeral_vpn::windows_adapter_protocol::{
    AdapterMessage as Frame, AdapterReceipt, AddressDecisionOutcome, AddressSetupOutcome,
    AddressSetupStatus, read_adapter_message, write_adapter_message,
};
use std::{
    io,
    time::{Duration, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::watch,
    time::{Instant, timeout},
};

const CLOSE_WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    AdapterOnly,
    WithAddresses,
    WithForwarding,
}

pub(crate) fn prepare_for(
    purpose: Purpose,
    binding: &LeaseBinding,
    config: &ClientConfiguration,
) -> Frame {
    match purpose {
        Purpose::AdapterOnly => Frame::Prepare {
            binding: binding.clone(),
        },
        Purpose::WithForwarding => Frame::PrepareForwardingSetup {
            binding: binding.clone(),
            configuration: config.clone(),
        },
        Purpose::WithAddresses => Frame::PrepareAddressSetup {
            binding: binding.clone(),
            configuration: config.clone(),
        },
    }
}

pub(super) fn unix_seconds() -> io::Result<u64> {
    UNIX_EPOCH
        .elapsed()
        .map(|elapsed| elapsed.as_secs())
        .map_err(io::Error::other)
}

pub(super) async fn negotiate(
    rd: &mut (impl AsyncRead + Unpin),
    wr: &mut (impl AsyncWrite + Unpin),
    binding: &LeaseBinding,
    adapter: AdapterReceipt,
    stop: &mut watch::Receiver<bool>,
    expiry: u64,
    check_peer: impl Fn() -> io::Result<()> + Sync,
    authorize: impl Fn() -> io::Result<()> + Sync,
    record: impl Fn(AddressSetupStatus),
) -> io::Result<Option<Frame>> {
    let remaining = expiry.saturating_sub(unix_seconds()?);
    // Same bound as the validated authority lease. Never silently shorten an
    // otherwise authorized deadline or accept a clock-discontinuous extension.
    if remaining > 3600 {
        return Err(invalid());
    }
    let deadline = Instant::now() + Duration::from_secs(remaining);
    let (decision, closing) =
        reply_or_close(rd, wr, binding, adapter, stop, deadline, &check_peer).await?;
    check_peer()?;
    let decision = match decision {
        Frame::AddressDecision {
            binding: b,
            adapter: a,
            decision,
        } if &b == binding && a == adapter => decision,
        frame if terminal_for(&frame, binding, adapter) => {
            record(AddressSetupStatus::Interrupted);
            return Ok(Some(frame));
        }
        _ => return Err(invalid()),
    };
    match decision {
        AddressDecisionOutcome::Declined => {
            record(AddressSetupStatus::Declined);
            return if closing {
                finish_crossing(rd, binding, adapter, &check_peer)
                    .await
                    .map(Some)
            } else {
                Ok(None)
            };
        }
        AddressDecisionOutcome::Failed => {
            record(AddressSetupStatus::Failed);
            if !closing {
                send_close(wr, binding, adapter, &check_peer).await?;
            }
            return finish_crossing(rd, binding, adapter, &check_peer)
                .await
                .map(Some);
        }
        AddressDecisionOutcome::Approved if closing => {
            record(AddressSetupStatus::Interrupted);
            return finish_crossing(rd, binding, adapter, &check_peer)
                .await
                .map(Some);
        }
        AddressDecisionOutcome::Approved => {}
    }
    let current = || {
        check_peer()?;
        authorize()
    };
    let mut guarded = FirstCommandWriter {
        stream: wr,
        stop: stop.clone(),
        deadline,
        attempted: false,
        before_poll: &current,
        on_submit: &|| {},
    };
    let commit = Frame::CommitAddresses {
        binding: binding.clone(),
        adapter,
    };
    let sent = while_live(
        deadline,
        stop.clone(),
        write_adapter_message(&mut guarded, &commit),
    )
    .await;
    let attempted = guarded.attempted;
    drop(guarded);
    if let Err(error) = sent {
        record(AddressSetupStatus::Interrupted);
        if attempted {
            return Err(error);
        }
        send_close(wr, binding, adapter, &check_peer).await?;
        return finish_crossing(rd, binding, adapter, &check_peer)
            .await
            .map(Some);
    }
    record(AddressSetupStatus::AwaitingAddressObservation);
    let (reply, closing) =
        reply_or_close(rd, wr, binding, adapter, stop, deadline, &check_peer).await?;
    check_peer()?;
    match reply {
        Frame::AddressesReported {
            binding: b,
            adapter: a,
            outcome,
        } if &b == binding && a == adapter => {
            let observed = match outcome {
                AddressSetupOutcome::AddressesPreferred => AddressSetupStatus::AddressesPreferred,
                AddressSetupOutcome::Failed => AddressSetupStatus::Failed,
            };
            record(observed);
            if !closing && outcome == AddressSetupOutcome::AddressesPreferred {
                return Ok(None);
            }
            if !closing {
                send_close(wr, binding, adapter, &check_peer).await?;
            }
            finish_crossing(rd, binding, adapter, &check_peer)
                .await
                .map(Some)
        }
        frame if terminal_for(&frame, binding, adapter) => {
            record(AddressSetupStatus::Interrupted);
            Ok(Some(frame))
        }
        _ => Err(invalid()),
    }
}

async fn reply_or_close(
    rd: &mut (impl AsyncRead + Unpin),
    wr: &mut (impl AsyncWrite + Unpin),
    binding: &LeaseBinding,
    adapter: AdapterReceipt,
    stop: &mut watch::Receiver<bool>,
    deadline: Instant,
    check_peer: &impl Fn() -> io::Result<()>,
) -> io::Result<(Frame, bool)> {
    let reply = read_adapter_message(rd);
    tokio::pin!(reply);
    tokio::select! { biased;
        frame = &mut reply => Ok((frame?, false)),
        _ = async { tokio::select! {
            _ = stop.wait_for(|stopped| *stopped) => {},
            _ = tokio::time::sleep_until(deadline) => {},
        }} => {
            send_close(wr, binding, adapter, check_peer).await?;
            // Close is fully written. The original helper may still be in its
            // local modal. Keep this aligned read alive until terminal or loss.
            let frame = reply.await?;
            Ok((frame,true))
        }
    }
}

async fn send_close(
    wr: &mut (impl AsyncWrite + Unpin),
    binding: &LeaseBinding,
    adapter: AdapterReceipt,
    check_peer: &impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    check_peer()?;
    timeout(
        CLOSE_WAIT,
        write_adapter_message(
            wr,
            &Frame::Close {
                binding: binding.clone(),
                adapter: Some(adapter),
            },
        ),
    )
    .await
    .map_err(|_| io::ErrorKind::TimedOut)?
}

async fn finish_crossing(
    rd: &mut (impl AsyncRead + Unpin),
    binding: &LeaseBinding,
    adapter: AdapterReceipt,
    check_peer: &impl Fn() -> io::Result<()>,
) -> io::Result<Frame> {
    let frame = read_adapter_message(rd).await?;
    check_peer()?;
    if terminal_for(&frame, binding, adapter) {
        Ok(frame)
    } else {
        Err(invalid())
    }
}

fn terminal_for(frame: &Frame, binding: &LeaseBinding, adapter: AdapterReceipt) -> bool {
    matches!(frame, Frame::Closed { binding: b, adapter: Some(a) }
        | Frame::CleanupPending { binding: b, adapter: Some(a) } if b == binding && *a == adapter)
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "original Windows address decision rejected",
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use centeral_sdk::{
        protocol::SessionOperationId,
        vpn::{ClientConfiguration, ClientDnsPolicy, ExitDestinationPolicy, ExitNetwork},
    };
    use std::cell::Cell;
    use tokio::io::AsyncWriteExt;

    pub(crate) fn fixture() -> (LeaseBinding, ClientConfiguration, AdapterReceipt) {
        let configuration = ClientConfiguration {
            network: ExitNetwork {
                mtu: 1280,
                ipv4: "10.44.0.2".parse().unwrap(),
                ipv6: None,
                dns: vec!["1.1.1.1".parse().unwrap()],
                dns_service: None,
            },
            access: ExitDestinationPolicy::InternetOnly,
            expires_at_unix_seconds: unix_seconds().unwrap() + 60,
            dns_policy: ClientDnsPolicy::ExitOnly,
        };
        let binding = LeaseBinding {
            provider_instance_id: "provider".into(),
            provider_generation: 2,
            account_id: "account".into(),
            session_id: "original".into(),
            owner_app_id: "owner".into(),
            peer_account_id: "peer".into(),
            peer_id: "device".into(),
            operation_id: SessionOperationId {
                namespace: "0123456789abcdef0123456789abcdef".into(),
                sequence: 3,
            },
            lease_id: "lease".into(),
            underlay_epoch: 4,
            config_digest: configuration.digest().unwrap(),
        };
        let adapter = AdapterReceipt {
            interface_luid: std::num::NonZeroU64::new(41).unwrap(),
            interface_guid: [1; 16],
        };
        (binding, configuration, adapter)
    }

    #[tokio::test]
    async fn exact_local_address_decision_can_commit_setup_but_decline_cannot() {
        for approved in [false, true] {
            let (binding, config, adapter) = fixture();
            let (provider, mut helper) = tokio::io::duplex(8192);
            let (mut rd, mut wr) = tokio::io::split(provider);
            let (_owner, mut stop) = watch::channel(false);
            let sent = std::sync::atomic::AtomicBool::new(false);
            let status = Cell::new(AddressSetupStatus::NotRequested);
            let server = async {
                let result = negotiate(
                    &mut rd,
                    &mut wr,
                    &binding,
                    adapter,
                    &mut stop,
                    config.expires_at_unix_seconds,
                    || Ok(()),
                    || {
                        sent.store(true, std::sync::atomic::Ordering::Release);
                        Ok(())
                    },
                    |observed| status.set(observed),
                )
                .await;
                wr.shutdown().await.unwrap();
                result
            };
            let client = async {
                write_adapter_message(
                    &mut helper,
                    &Frame::AddressDecision {
                        binding: binding.clone(),
                        adapter,
                        decision: if approved {
                            AddressDecisionOutcome::Approved
                        } else {
                            AddressDecisionOutcome::Declined
                        },
                    },
                )
                .await
                .unwrap();
                if approved {
                    assert_eq!(
                        read_adapter_message(&mut helper).await.unwrap(),
                        Frame::CommitAddresses {
                            binding: binding.clone(),
                            adapter
                        }
                    );
                    write_adapter_message(
                        &mut helper,
                        &Frame::AddressesReported {
                            binding: binding.clone(),
                            adapter,
                            outcome: AddressSetupOutcome::AddressesPreferred,
                        },
                    )
                    .await
                    .unwrap();
                } else {
                    assert_eq!(
                        read_adapter_message(&mut helper).await.unwrap_err().kind(),
                        io::ErrorKind::UnexpectedEof
                    );
                }
            };
            let (result, ()) = tokio::join!(server, client);
            assert_eq!(result.unwrap(), None);
            assert_eq!(sent.load(std::sync::atomic::Ordering::Acquire), approved);
            assert_eq!(
                status.get(),
                if approved {
                    AddressSetupStatus::AddressesPreferred
                } else {
                    AddressSetupStatus::Declined
                }
            );
        }
    }

    #[tokio::test]
    async fn stopped_or_expired_address_setup_closes_without_a_commit() {
        for stop_first in [false, true] {
            let (binding, config, adapter) = fixture();
            let (provider, mut helper) = tokio::io::duplex(8192);
            let (mut rd, mut wr) = tokio::io::split(provider);
            let (_owner, mut stop) = watch::channel(stop_first);
            let expiry = if stop_first {
                config.expires_at_unix_seconds
            } else {
                unix_seconds().unwrap()
            };
            let server = negotiate(
                &mut rd,
                &mut wr,
                &binding,
                adapter,
                &mut stop,
                expiry,
                || Ok(()),
                || panic!("address mutation authorized after Stop/expiry"),
                |_| {},
            );
            let client = async {
                assert_eq!(
                    read_adapter_message(&mut helper).await.unwrap(),
                    Frame::Close {
                        binding: binding.clone(),
                        adapter: Some(adapter)
                    }
                );
                // A crossing approval must be drained without a second authorization.
                write_adapter_message(
                    &mut helper,
                    &Frame::AddressDecision {
                        binding: binding.clone(),
                        adapter,
                        decision: AddressDecisionOutcome::Approved,
                    },
                )
                .await
                .unwrap();
                write_adapter_message(
                    &mut helper,
                    &Frame::Closed {
                        binding: binding.clone(),
                        adapter: Some(adapter),
                    },
                )
                .await
                .unwrap();
            };
            let (result, ()) = tokio::join!(server, client);
            assert_eq!(
                result.unwrap(),
                Some(Frame::Closed {
                    binding,
                    adapter: Some(adapter)
                })
            );
        }
    }
    #[test]
    fn ordinary_adapter_setup_does_not_offer_addresses_or_an_address_configuration() {
        let (binding, configuration, _) = fixture();
        assert_eq!(
            prepare_for(Purpose::AdapterOnly, &binding, &configuration),
            Frame::Prepare {
                binding: binding.clone()
            }
        );
        assert_eq!(
            prepare_for(Purpose::WithAddresses, &binding, &configuration),
            Frame::PrepareAddressSetup {
                binding,
                configuration
            }
        );
    }

    #[tokio::test]
    async fn failed_native_setup_is_recorded_and_immediately_closed() {
        {
            let outcome = AddressSetupOutcome::Failed;
            let observed = AddressSetupStatus::Failed;
            let (binding, config, adapter) = fixture();
            let (provider, mut helper) = tokio::io::duplex(8192);
            let (mut rd, mut wr) = tokio::io::split(provider);
            let (_owner, mut stop) = watch::channel(false);
            let status = Cell::new(AddressSetupStatus::AwaitingLocalDecision);
            let server = negotiate(
                &mut rd,
                &mut wr,
                &binding,
                adapter,
                &mut stop,
                config.expires_at_unix_seconds,
                || Ok(()),
                || Ok(()),
                |value| status.set(value),
            );
            let client = async {
                write_adapter_message(
                    &mut helper,
                    &Frame::AddressDecision {
                        binding: binding.clone(),
                        adapter,
                        decision: AddressDecisionOutcome::Approved,
                    },
                )
                .await
                .unwrap();
                assert_eq!(
                    read_adapter_message(&mut helper).await.unwrap(),
                    Frame::CommitAddresses {
                        binding: binding.clone(),
                        adapter
                    }
                );
                write_adapter_message(
                    &mut helper,
                    &Frame::AddressesReported {
                        binding: binding.clone(),
                        adapter,
                        outcome,
                    },
                )
                .await
                .unwrap();
                assert_eq!(
                    read_adapter_message(&mut helper).await.unwrap(),
                    Frame::Close {
                        binding: binding.clone(),
                        adapter: Some(adapter)
                    }
                );
                assert_eq!(status.get(), observed);
                write_adapter_message(
                    &mut helper,
                    &Frame::CleanupPending {
                        binding: binding.clone(),
                        adapter: Some(adapter),
                    },
                )
                .await
                .unwrap();
            };
            let (result, ()) = tokio::join!(server, client);
            assert_eq!(
                result.unwrap(),
                Some(Frame::CleanupPending {
                    binding,
                    adapter: Some(adapter)
                })
            );
        }
    }
    #[tokio::test]
    async fn stop_waits_for_late_original_dialog_reply_without_authorizing() {
        let (binding, config, adapter) = fixture();
        let (provider, mut helper) = tokio::io::duplex(8192);
        let (mut read, mut write) = tokio::io::split(provider);
        let (_owner, mut stop) = watch::channel(true);
        let observed = Cell::new(AddressSetupStatus::AwaitingLocalDecision);
        let server = negotiate(
            &mut read,
            &mut write,
            &binding,
            adapter,
            &mut stop,
            config.expires_at_unix_seconds,
            || Ok(()),
            || panic!("old approval crossed stopped operation"),
            |state| observed.set(state),
        );
        let peer = async {
            assert_eq!(
                read_adapter_message(&mut helper).await.unwrap(),
                Frame::Close {
                    binding: binding.clone(),
                    adapter: Some(adapter)
                }
            );
            // The live modal unwinds on its own later; no new endpoint grants it admission.
            tokio::time::sleep(Duration::from_millis(25)).await;
            assert_eq!(observed.get(), AddressSetupStatus::AwaitingLocalDecision);
            write_adapter_message(
                &mut helper,
                &Frame::AddressDecision {
                    binding: binding.clone(),
                    adapter,
                    decision: AddressDecisionOutcome::Approved,
                },
            )
            .await
            .unwrap();
            write_adapter_message(
                &mut helper,
                &Frame::Closed {
                    binding: binding.clone(),
                    adapter: Some(adapter),
                },
            )
            .await
            .unwrap();
        };
        let (reply, ()) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(server, peer) })
                .await
                .unwrap();
        assert_eq!(
            reply.unwrap(),
            Some(Frame::Closed {
                binding,
                adapter: Some(adapter)
            })
        );
        assert_eq!(observed.get(), AddressSetupStatus::Interrupted);
    }
}
