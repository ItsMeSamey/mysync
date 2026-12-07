use super::windows_adapter_first_write::{FirstCommandWriter, while_live};
use centeral_sdk::underlay::LeaseBinding;
use centeral_vpn::windows_adapter_protocol::{
    AdapterMessage as Frame, read_adapter_message, write_adapter_message,
};
use std::io;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::watch,
    time::Instant,
};
/// A Prepare only requests the local review. The native helper may enter its
/// provisioning boundary only after this separate exact post-dialog commit.
pub(super) async fn after_local_decision(
    rd: &mut (impl AsyncRead + Unpin),
    wr: &mut (impl AsyncWrite + Unpin),
    binding: &LeaseBinding,
    stopped: &watch::Receiver<bool>,
    deadline: Instant,
    peer: impl Fn() -> io::Result<()> + Sync,
    authorize: impl Fn() -> io::Result<()> + Sync,
    commit_started: &std::sync::atomic::AtomicBool,
) -> io::Result<Frame> {
    let decision = while_live(deadline, stopped.clone(), read_adapter_message(rd)).await?;
    peer()?;
    match decision {
        Frame::LocalConsent { binding: b } if &b == binding => {
            authorize()?;
            let current = || {
                peer()?;
                authorize()
            };
            let submitted = || commit_started.store(true, std::sync::atomic::Ordering::Release);
            let mut authorize = FirstCommandWriter {
                stream: wr,
                stop: stopped.clone(),
                deadline,
                attempted: false,
                before_poll: &current,
                on_submit: &submitted,
            };
            while_live(
                deadline,
                stopped.clone(),
                write_adapter_message(
                    &mut authorize,
                    &Frame::CommitProvisioning {
                        binding: binding.clone(),
                    },
                ),
            )
            .await?;
            // A complete Commit may already be executing. The next read carries
            // receipts for that original effect and stays aligned across Stop.
            // No further native authorization is possible through this read.
            let receipt_deadline = deadline + std::time::Duration::from_secs(10);
            let reply = tokio::time::timeout_at(receipt_deadline, read_adapter_message(rd))
                .await
                .map_err(|_| io::ErrorKind::TimedOut)??;
            peer()?;
            Ok(reply)
        }
        Frame::Failed { .. } | Frame::Closed { .. } | Frame::CleanupPending { .. } => Ok(decision),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "original helper local consent missing",
        )),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::SessionOperationId;
    use centeral_vpn::windows_adapter_protocol::{AdapterCleanup, AdapterFailureBoundary};
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };
    fn binding() -> LeaseBinding {
        LeaseBinding {
            provider_instance_id: "original".into(),
            provider_generation: 3,
            account_id: "local".into(),
            session_id: "vpn".into(),
            owner_app_id: "owned".into(),
            peer_account_id: "remote".into(),
            peer_id: "device".into(),
            operation_id: SessionOperationId {
                namespace: "0123456789abcdef0123456789abcdef".into(),
                sequence: 4,
            },
            lease_id: "issued".into(),
            underlay_epoch: 7,
            config_digest: "ab".repeat(32),
        }
    }
    #[tokio::test]
    async fn commit_requires_exact_local_consent_and_live_authority() {
        for (valid, live) in [(false, true), (true, false), (true, true)] {
            let binding = binding();
            let mut offered = binding.clone();
            if !valid {
                offered.underlay_epoch += 1;
            }
            let (mut rx, mut helper_tx) = tokio::io::duplex(8192);
            let (mut tx, mut helper_rx) = tokio::io::duplex(8192);
            let (_owner, stop) = watch::channel(false);
            let attempted = AtomicBool::new(false);
            let deadline = Instant::now() + Duration::from_secs(2);
            let original = binding.clone();
            let peer = async move {
                write_adapter_message(&mut helper_tx, &Frame::LocalConsent { binding: offered })
                    .await
                    .unwrap();
                if valid && live {
                    assert!(
                        matches!(read_adapter_message(&mut helper_rx).await.unwrap(),Frame::CommitProvisioning{binding:b} if b==original)
                    );
                    write_adapter_message(
                        &mut helper_tx,
                        &Frame::Failed {
                            binding: original,
                            boundary: AdapterFailureBoundary::AfterInitialization,
                            cleanup: AdapterCleanup::Closed,
                        },
                    )
                    .await
                    .unwrap();
                }
                helper_rx
            };
            let authorize = || {
                if live {
                    Ok(())
                } else {
                    Err(io::ErrorKind::Interrupted.into())
                }
            };
            let (reply, mut helper_rx) = tokio::join!(
                after_local_decision(
                    &mut rx,
                    &mut tx,
                    &binding,
                    &stop,
                    deadline,
                    || Ok(()),
                    authorize,
                    &attempted
                ),
                peer
            );
            assert_eq!(reply.is_ok(), valid && live);
            assert_eq!(attempted.load(Ordering::Acquire), valid && live);
            drop(tx);
            use tokio::io::AsyncReadExt;
            let mut rest = Vec::new();
            helper_rx.read_to_end(&mut rest).await.unwrap();
            assert!(rest.is_empty());
        }
    }
    #[tokio::test]
    async fn post_commit_stop_preserves_the_original_receipt_read() {
        let binding = binding();
        let (mut provider_read, mut helper_write) = tokio::io::duplex(8192);
        let (mut provider_write, mut helper_read) = tokio::io::duplex(8192);
        let (stop, stopped) = watch::channel(false);
        let attempted = AtomicBool::new(false);
        let helper = async {
            write_adapter_message(
                &mut helper_write,
                &Frame::LocalConsent {
                    binding: binding.clone(),
                },
            )
            .await
            .unwrap();
            let commit = read_adapter_message(&mut helper_read).await.unwrap();
            assert!(matches!(commit, Frame::CommitProvisioning { binding: b } if b == binding));
            stop.send_replace(true);
            tokio::task::yield_now().await;
            write_adapter_message(
                &mut helper_write,
                &Frame::CleanupPending {
                    binding: binding.clone(),
                    adapter: None,
                },
            )
            .await
            .unwrap();
        };
        let (reply, ()) = tokio::join!(
            after_local_decision(
                &mut provider_read,
                &mut provider_write,
                &binding,
                &stopped,
                Instant::now() + Duration::from_secs(2),
                || Ok(()),
                || Ok(()),
                &attempted,
            ),
            helper
        );
        assert!(attempted.load(Ordering::Acquire));
        assert!(
            matches!(reply.unwrap(), Frame::CleanupPending { binding: b, adapter: None } if b == binding)
        );
    }
}
