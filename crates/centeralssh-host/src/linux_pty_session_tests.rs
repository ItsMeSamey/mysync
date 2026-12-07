use super::*;
use std::future::{Future, poll_fn};
use std::os::fd::AsRawFd;
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::task::Poll;

#[tokio::test]
async fn cancelled_pidfd_wait_retains_owner_and_retries_to_real_exit() {
    // This shell runs only a builtin read: keeping stdin open keeps the child
    // alive, and closing it provides ordinary cleanup even if the scenario
    // fails before sending its pidfd signal. There are no descendant fixtures.
    let mut child = tokio::process::Command::new("/bin/sh")
        .args(["-c", "IFS= read -r line"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn owned read fixture");
    let input = child.stdin.take().expect("fixture input is piped");
    let scenario = async {
        let pid = child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .and_then(Pid::from_raw)
            .ok_or_else(|| io::Error::other("owned child PID missing"))?;
        let fd = pidfd_open(pid, PidfdFlags::empty())?;
        let descriptor = fd.as_raw_fd();
        let mut member = Member {
            pid,
            fd: Some(MemberFd::Plain(fd)),
            hup_requested: false,
        };

        {
            let wait = member.wait_exited();
            tokio::pin!(wait);
            // Poll explicitly before imposing the deadline, so scheduler delay
            // cannot make an unpolled wait look successfully cancelled.
            let first = poll_fn(|cx| Poll::Ready(wait.as_mut().poll(cx))).await;
            if !first.is_pending() {
                return Err(io::Error::other(format!(
                    "live child's exit wait did not stay pending: {first:?}"
                )));
            }
            if let Ok(result) = tokio::time::timeout(Duration::from_millis(30), &mut wait).await {
                return Err(io::Error::other(format!(
                    "live child's exit wait completed before cancellation: {result:?}"
                )));
            }
        }
        if !matches!(member.fd.as_ref(), Some(MemberFd::Registered(_))) {
            return Err(io::Error::other("cancelled wait lost its reactor registration"));
        }
        if member.descriptor().as_raw_fd() != descriptor || member.exited()? {
            return Err(io::Error::other("cancelled wait lost the live pidfd"));
        }

        // Reuse the retained capability for both termination and a new wait.
        // Neither readiness nor a dropped future is accepted as a child reap.
        member.signal(Signal::KILL)?;
        tokio::time::timeout(Duration::from_secs(5), member.wait_exited())
            .await
            .map_err(|_| io::Error::other("signaled child exit was not observed"))??;
        if member.descriptor().as_raw_fd() != descriptor || !member.exited()? {
            return Err(io::Error::other("retry did not retain the exited pidfd"));
        }
        Ok::<(), io::Error>(())
    }
    .await;

    // Always release the builtin read and await the actual child before any
    // scenario assertion. kill_on_drop is only a panic fallback, never proof.
    drop(input);
    let reaped = child.wait().await;
    scenario.expect("cancelled wait preserves ownership and confirms a real exit");
    assert_eq!(
        reaped.expect("owned child was actually reaped").signal(),
        Some(Signal::KILL.as_raw()),
        "only the retained pidfd's signal should terminate the successful fixture"
    );
}
