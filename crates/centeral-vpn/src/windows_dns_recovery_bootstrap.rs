//! Bounded DNS-only payload on the package-verified original elevation pipe.
use super::rejected;
use serde::{Deserialize, Serialize};
use std::{
    future::Future,
    io,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::Instant,
};

const MAGIC: [u8; 6] = *b"CVDR\x01\x00";
const READY: [u8; 8] = *b"CVDR\x01\x00Y\x00";
const COMMIT: [u8; 8] = *b"CVDR\x01\x00C\x00";
const RESULT: [u8; 7] = *b"CVDR\x01\x00R";
const ACK: [u8; 8] = *b"CVDR\x01\x00A\x00";
const LIMIT: usize = 4096;
const MAX_SCOPE: Duration = Duration::from_secs(120);

/// Data from the verified original Provider. The SID belongs to the retained
/// process pin, rather than the request. No VPN binding or session is needed.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsDnsRecoveryStartup {
    pub path: Vec<u16>,
    pub volume_serial: u64,
    pub file_id: [u8; 16],
    pub account: String,
    pub app: String,
    pub not_after_unix_seconds: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowsDnsRecoveryOutcome {
    Reconciled,
    Declined,
    Pending,
}

impl WindowsDnsRecoveryStartup {
    fn valid_scope(&self) -> bool {
        !self.path.is_empty()
            && self.path.len() <= 384
            && !self.path.contains(&0)
            && self.file_id != [0; 16]
            && self.account.len() == 64
            && self.account.bytes().all(|byte| byte.is_ascii_hexdigit())
            && matches!(
                self.app.as_str(),
                "com.smallthingz.centeral.network" | "com.smallthingz.centeral.network.qa"
            )
    }

    pub(super) fn deadline(&self) -> io::Result<Instant> {
        if !self.valid_scope() {
            return Err(rejected());
        }
        let now = UNIX_EPOCH.elapsed().map_err(io::Error::other)?;
        let monotonic = Instant::now();
        let remaining = Duration::from_secs(self.not_after_unix_seconds)
            .checked_sub(now)
            .filter(|duration| !duration.is_zero() && *duration <= MAX_SCOPE)
            .ok_or(io::ErrorKind::TimedOut)?;
        monotonic.checked_add(remaining).ok_or_else(rejected)
    }

    fn encode(&self) -> io::Result<Vec<u8>> {
        self.deadline()?;
        let payload = serde_json::to_vec(self).map_err(|_| rejected())?;
        if !(1..=LIMIT).contains(&payload.len()) {
            return Err(rejected());
        }
        let mut frame = Vec::with_capacity(8 + payload.len());
        frame.extend(MAGIC);
        frame.extend((payload.len() as u16).to_be_bytes());
        frame.extend(payload);
        Ok(frame)
    }
}

pub(super) async fn receive_startup(
    stream: &mut (impl AsyncRead + Unpin),
) -> io::Result<WindowsDnsRecoveryStartup> {
    let mut header = [0; 8];
    stream.read_exact(&mut header).await?;
    let len = usize::from(u16::from_be_bytes([header[6], header[7]]));
    if header[..6] != MAGIC || !(1..=LIMIT).contains(&len) {
        return Err(rejected());
    }
    let mut payload = vec![0; len];
    stream.read_exact(&mut payload).await?;
    let startup: WindowsDnsRecoveryStartup =
        serde_json::from_slice(&payload).map_err(|_| rejected())?;
    startup.deadline()?;
    Ok(startup)
}

pub(super) async fn send_recovery(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    startup: &WindowsDnsRecoveryStartup,
    check_original: impl Fn() -> io::Result<()>,
    authorize_original_dispatch: impl Fn() -> io::Result<()>,
) -> io::Result<WindowsDnsRecoveryOutcome> {
    let frame = startup.encode()?;
    check_original()?;
    authorize_original_dispatch()?;
    check_original()?;
    startup.deadline()?;
    stream.write_all(&frame).await?;
    stream.flush().await?;
    let mut result = [0; 8];
    stream.read_exact(&mut result).await?;
    check_original()?;
    let committed = result == READY;
    if committed {
        authorize_original_dispatch()?;
        check_original()?;
        startup.deadline()?;
        stream.write_all(&COMMIT).await?;
        stream.flush().await?;
        stream.read_exact(&mut result).await?;
        check_original()?;
    }
    if result[..7] != RESULT {
        return Err(rejected());
    }
    let outcome = match result[7] {
        0 => WindowsDnsRecoveryOutcome::Reconciled,
        1 => WindowsDnsRecoveryOutcome::Declined,
        2 => WindowsDnsRecoveryOutcome::Pending,
        _ => return Err(rejected()),
    };
    if !committed && outcome == WindowsDnsRecoveryOutcome::Reconciled {
        return Err(rejected());
    }
    stream.write_all(&ACK).await?;
    stream.flush().await?;
    Ok(outcome)
}

pub(super) async fn wait_for_commit(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    check_original: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    check_original()?;
    stream.write_all(&READY).await?;
    stream.flush().await?;
    let mut commit = [0; COMMIT.len()];
    stream.read_exact(&mut commit).await?;
    if commit != COMMIT {
        return Err(rejected());
    }
    check_original()
}

/// The original stream is silent while either worker is pending. Any byte or
/// EOF means authority is lost. Preserve the worker to join its exact outcome.
/// A pending one-byte read can be dropped when the worker wins: the first
/// legitimate byte won't be sent until the next outbound phase begins.
pub(super) async fn await_original_worker<T>(
    stream: &mut (impl AsyncRead + Unpin),
    withdrawn: &AtomicBool,
    worker: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    tokio::pin!(worker);
    let mut unexpected = [0; 1];
    tokio::select! { biased;
        event = stream.read_exact(&mut unexpected) => {
            withdrawn.store(true, Ordering::Release);
            let _ = worker.await;
            Err(event.err().unwrap_or_else(rejected))
        }
        outcome = &mut worker => outcome,
    }
}

pub(super) async fn send_outcome(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    outcome: WindowsDnsRecoveryOutcome,
    check_original: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    let mut result = [0; 8];
    result[..7].copy_from_slice(&RESULT);
    result[7] = match outcome {
        WindowsDnsRecoveryOutcome::Reconciled => 0,
        WindowsDnsRecoveryOutcome::Declined => 1,
        WindowsDnsRecoveryOutcome::Pending => 2,
    };
    check_original()?;
    stream.write_all(&result).await?;
    stream.flush().await?;
    let mut ack = [0; 8];
    stream.read_exact(&mut ack).await?;
    if ack != ACK {
        return Err(rejected());
    }
    check_original()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn startup() -> WindowsDnsRecoveryStartup {
        WindowsDnsRecoveryStartup {
            path: r"C:\Centeral\original".encode_utf16().collect(),
            volume_serial: 7,
            file_id: [8; 16],
            account: "ab".repeat(32),
            app: "com.smallthingz.centeral.network".into(),
            not_after_unix_seconds: UNIX_EPOCH.elapsed().unwrap().as_secs() + 60,
        }
    }

    #[tokio::test]
    async fn dns_recovery_handshake_uses_only_exact_local_scope_and_result() {
        let startup = startup();
        let (mut parent, mut child) = tokio::io::duplex(32);
        let request = send_recovery(&mut parent, &startup, || Ok(()), || Ok(()));
        let recover = async {
            assert_eq!(receive_startup(&mut child).await.unwrap(), startup);
            wait_for_commit(&mut child, || Ok(())).await.unwrap();
            send_outcome(&mut child, WindowsDnsRecoveryOutcome::Pending, || Ok(())).await
        };
        let (seen, done) = tokio::join!(request, recover);
        assert_eq!(seen.unwrap(), WindowsDnsRecoveryOutcome::Pending);
        done.unwrap();
    }

    #[tokio::test]
    async fn revoked_original_dispatch_sends_no_recovery_bytes() {
        let startup = startup();
        let (mut parent, mut child) = tokio::io::duplex(32);
        let error = send_recovery(
            &mut parent,
            &startup,
            || Ok(()),
            || Err(io::ErrorKind::Interrupted.into()),
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        drop(parent);
        let mut bytes = Vec::new();
        child.read_to_end(&mut bytes).await.unwrap();
        assert!(bytes.is_empty());
    }

    #[tokio::test]
    async fn original_pipe_revocation_during_review_blocks_a_late_yes_without_abandoning_worker() {
        use std::sync::Arc;
        use tokio::{sync::oneshot, time::timeout};

        let (parent, mut child) = tokio::io::duplex(64);
        let (yes, late_decision) = oneshot::channel();
        let withdrawn = Arc::new(AtomicBool::new(false));
        let worker_joined = Arc::new(AtomicBool::new(false));
        let dispatched = Arc::new(AtomicBool::new(false));
        let in_child = Arc::clone(&withdrawn);
        let completed = Arc::clone(&worker_joined);
        let removal = Arc::clone(&dispatched);
        let child = tokio::spawn(async move {
            let reviewed = await_original_worker(&mut child, &in_child, async {
                let yes = late_decision.await.map_err(io::Error::other)?;
                completed.store(true, Ordering::Release);
                Ok(yes)
            })
            .await;
            if matches!(reviewed, Ok(true)) {
                removal.store(true, Ordering::Release);
            }
        });
        drop(parent);
        timeout(Duration::from_secs(1), async {
            while !withdrawn.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!child.is_finished());
        yes.send(true).unwrap();
        child.await.unwrap();
        assert!(worker_joined.load(Ordering::Acquire));
        assert!(!dispatched.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn original_provider_reauthorizes_after_yes_without_sending_commit_on_revocation() {
        use std::cell::Cell;
        let startup = startup();
        let current = Cell::new(true);
        let dispatches = Cell::new(0);
        let (mut parent, mut child) = tokio::io::duplex(64);
        let request = async {
            let result = send_recovery(
                &mut parent,
                &startup,
                || Ok(()),
                || {
                    dispatches.set(dispatches.get() + 1);
                    if current.get() {
                        Ok(())
                    } else {
                        Err(io::ErrorKind::Interrupted.into())
                    }
                },
            )
            .await;
            drop(parent);
            result
        };
        let review = async {
            assert_eq!(receive_startup(&mut child).await.unwrap(), startup);
            current.set(false);
            wait_for_commit(&mut child, || Ok(())).await
        };
        let (result, commit) = tokio::join!(request, review);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert!(commit.is_err());
        assert_eq!(dispatches.get(), 2);
    }

    #[tokio::test]
    async fn dns_recovery_rejects_expired_scope_and_never_infers_a_lost_outcome() {
        let mut startup = startup();
        startup.not_after_unix_seconds = UNIX_EPOCH.elapsed().unwrap().as_secs();
        assert_eq!(
            startup.encode().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        startup.not_after_unix_seconds += 60;
        let (mut parent, mut child) = tokio::io::duplex(32);
        let request = send_recovery(&mut parent, &startup, || Ok(()), || Ok(()));
        let recover = async move {
            receive_startup(&mut child).await.unwrap();
            child.write_all(b"CVBA\x01\x00\x00\x00").await.unwrap();
        };
        let (result, ()) = tokio::join!(request, recover);
        assert!(result.is_err());
    }
}
