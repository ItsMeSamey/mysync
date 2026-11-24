#![forbid(unsafe_code)]
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::oneshot;

pub(crate) async fn forward_output(
    mut input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    exit_notice: oneshot::Receiver<()>,
    mut remaining_read_wait: Duration,
) -> std::io::Result<()> {
    let mut exit_notice = Some(exit_notice);
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let count = read_output(
            &mut input,
            &mut buffer,
            &mut exit_notice,
            &mut remaining_read_wait,
        )
        .await?;
        if count == 0 {
            return Ok(());
        }
        // Do not restart or time out an accepted chunk: write_all may have
        // already sent a prefix when the owning shell exits.
        output.write_all(&buffer[..count]).await?;
    }
}

pub(crate) async fn read_output(
    input: &mut (impl AsyncRead + Unpin),
    buffer: &mut [u8],
    exit_notice: &mut Option<oneshot::Receiver<()>>,
    remaining_read_wait: &mut Duration,
) -> std::io::Result<usize> {
    if let Some(exited) = exit_notice {
        tokio::select! {
            biased;
            _ = exited => { *exit_notice = None; }
            result = input.read(buffer) => return result,
        }
    }
    // A descendant may retain the pipe after the shell exits. Accumulate only
    // time awaiting pipe reads, not time writing accepted bytes to a slow peer.
    // Ready tail bytes/EOF win timer ties. Continuously ready descendant output
    // can continue until ordinary disconnect/cancellation; this is no wall bound.
    let started = tokio::time::Instant::now();
    let result = tokio::select! {
        biased;
        result = input.read(buffer) => result,
        _ = tokio::time::sleep(*remaining_read_wait) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "shell output remained open after the shell exited",
        )),
    };
    *remaining_read_wait = remaining_read_wait.saturating_sub(started.elapsed());
    result
}
