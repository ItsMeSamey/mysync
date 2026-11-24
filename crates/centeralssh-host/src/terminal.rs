//! The PTY mode is explicit; legacy raw pipe sessions never enter this module.

use super::cleanup::CleanupRetry;
use super::pty_process::{OwnedPtyProcess, PtyIo};
use super::{
    CleanupReason, ControlFrame, ControlReader, DESCENDANT_READ_WAIT, HANDSHAKE_LIMIT, HostConfig,
    bounded_error, cancelled_frame, send_frame, stopped,
};
use centeral_sdk::terminal_stream::{self, ClientFrame, ServerFrame, TerminalSize, VERSION};
use std::io;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, tcp::OwnedWriteHalf};
use tokio::sync::{oneshot, watch};

type SessionOutcome = (CleanupReason, Option<String>, Option<String>);

struct SpawnFailure {
    error: io::Error,
    cleanup: Option<(OwnedPtyProcess, PtyIo)>,
}

#[allow(
    clippy::result_large_err,
    reason = "Failed spawning retains the process and PTY owners until cleanup completes"
)]
async fn spawn(config: &HostConfig) -> Result<(OwnedPtyProcess, PtyIo), SpawnFailure> {
    let initial = TerminalSize {
        columns: 80,
        rows: 24,
    };
    #[cfg(all(unix, not(target_os = "android")))]
    {
        OwnedPtyProcess::spawn(config, initial).map_err(|error| SpawnFailure {
            error,
            cleanup: None,
        })
    }
    #[cfg(windows)]
    {
        OwnedPtyProcess::spawn(config, initial)
            .await
            .map_err(|failure| SpawnFailure {
                error: failure.error,
                cleanup: failure.cleanup,
            })
    }
}

pub(super) async fn run(
    config: Arc<HostConfig>,
    data: TcpStream,
    control: &mut ControlReader,
    control_write: &mut OwnedWriteHalf,
    key: &(String, String),
    stop: &mut watch::Receiver<bool>,
    mut cleanup: CleanupRetry,
) -> SessionOutcome {
    // Keep the spawn operation owned. Cancellation is observed immediately after
    // ownership transfer; no partially spawned child is abandoned by select!.
    let (mut child, mut pty) = match spawn(&config).await {
        Ok(value) => value,
        Err(failure) => {
            let mut text = bounded_error(&failure.error);
            if let Some((mut child, io)) = failure.cleanup {
                let (_, cleanup_error) = finish_owned(&mut child, io, &mut cleanup).await;
                if let Some(error) = cleanup_error {
                    text.push_str("; cleanup: ");
                    text.push_str(&error);
                    text = bounded_error(&io::Error::other(text));
                }
            }
            return (CleanupReason::Cancelled, Some(text), None);
        }
    };
    let (mut input, mut output) = data.into_split();
    let started = if *stop.borrow() {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "terminal host is stopping",
        ))
    } else {
        send_frame(
            control_write,
            &ControlFrame::Started {
                session_id: key.0.clone(),
                attempt: key.1.clone(),
            },
        )
        .await
    };
    let outcome = match started {
        Ok(()) => {
            relay(
                &mut child,
                &mut pty,
                &mut input,
                &mut output,
                control,
                key,
                stop,
            )
            .await
        }
        Err(error) => Err(error),
    };

    // All pump futures and their borrows are gone before this one cleanup wait.
    // A failed cleanup parks this exact owner for the application's explicit
    // Retry cleanup action. It cannot become a completion receipt or be dropped.
    let (status, cleanup_error) = finish_owned(&mut child, pty, &mut cleanup).await;
    if let Some(error) = cleanup_error {
        return (CleanupReason::Cancelled, Some(error), None);
    }
    match outcome {
        Ok(CleanupReason::Completed) => {
            let exited = tokio::time::timeout(
                HANDSHAKE_LIMIT,
                terminal_stream::write_server_frame(
                    &mut output,
                    &ServerFrame::Exited {
                        code: status.code(),
                    },
                ),
            )
            .await;
            match exited {
                Ok(Ok(())) => (CleanupReason::Completed, None, None),
                Ok(Err(error)) => (CleanupReason::Cancelled, Some(bounded_error(&error)), None),
                Err(_) => (
                    CleanupReason::Cancelled,
                    Some("Terminal output receiver stopped reading".into()),
                    None,
                ),
            }
        }
        Ok(reason) => (reason, None, None),
        Err(error) => (CleanupReason::Cancelled, Some(bounded_error(&error)), None),
    }
}

async fn finish_owned(
    child: &mut OwnedPtyProcess,
    io: PtyIo,
    cleanup: &mut CleanupRetry,
) -> (std::process::ExitStatus, Option<String>) {
    let mut result = child.finish(io).await;
    let mut first_error = None;
    loop {
        match result {
            Ok(status) => {
                cleanup.resolved();
                return (status, first_error);
            }
            Err(error) => {
                first_error.get_or_insert_with(|| bounded_error(&error));
                cleanup.park(&error).await;
                result = child.retry_finish().await;
            }
        }
    }
}

async fn relay<R, W>(
    child: &mut OwnedPtyProcess,
    pty: &mut PtyIo,
    input: &mut R,
    output: &mut W,
    control: &mut ControlReader,
    key: &(String, String),
    stop: &mut watch::Receiver<bool>,
) -> io::Result<CleanupReason>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let hello = tokio::select! {
        biased;
        _ = stopped(stop) => return Ok(CleanupReason::Cancelled),
        frame = control.next() => {
            cancelled_frame(frame?, key)?;
            return Ok(CleanupReason::Cancelled);
        }
        result = tokio::time::timeout(
            HANDSHAKE_LIMIT,
            terminal_stream::read_client_frame(input),
        ) => result.map_err(|_| io::Error::new(
            io::ErrorKind::TimedOut,
            "Terminal negotiation timed out",
        ))??,
    };
    let Some(ClientFrame::Hello {
        version: VERSION,
        size,
    }) = hello
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Terminal stream did not begin with a supported Hello",
        ));
    };
    let parts = pty.parts_mut();
    parts.size.resize(size)?;
    tokio::time::timeout(
        HANDSHAKE_LIMIT,
        terminal_stream::write_server_frame(
            output,
            &ServerFrame::Ready {
                version: VERSION,
                size,
            },
        ),
    )
    .await
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "Terminal negotiation receiver stopped reading",
        )
    })??;

    let input_pump = async {
        loop {
            match terminal_stream::read_client_frame(input).await? {
                Some(ClientFrame::Input(bytes)) => parts.writer.write_all(&bytes).await?,
                Some(ClientFrame::Resize(size)) => parts.size.resize(size)?,
                Some(ClientFrame::EndInput) => {
                    // PTYs have no independent pipe-style write half-close.
                    // Send only the configured canonical EOF key, never a newline.
                    let eof = parts.size.eof_byte()?;
                    parts.writer.write_all(&[eof]).await?;
                    // This is one EOF-key event, not an input half-close. The
                    // shell may only consume buffered canonical input, and both
                    // later input and window-size events must remain serviceable.
                }
                Some(ClientFrame::Hello { .. }) => {
                    return Err::<(), io::Error>(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Terminal negotiation cannot repeat within a session",
                    ));
                }
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Terminal input transport closed",
                    ));
                }
            }
        }
    };
    let (leader_notice, output_exit_notice) = oneshot::channel();
    let output_pump = async {
        let mut output_exit_notice = Some(output_exit_notice);
        let mut remaining_read_wait = DESCENDANT_READ_WAIT;
        let mut buffer = [0; 16 * 1024];
        loop {
            let count = match super::output::read_output(
                parts.reader,
                &mut buffer,
                &mut output_exit_notice,
                &mut remaining_read_wait,
            )
            .await
            {
                Ok(count) => count,
                Err(error) if pty_read_eof(&error) => 0,
                Err(error) => return Err(error),
            };
            if count == 0 {
                return Ok(());
            }
            terminal_stream::write_server_frame(
                output,
                &ServerFrame::Output(buffer[..count].to_vec()),
            )
            .await?;
        }
    };
    tokio::pin!(input_pump, output_pump);
    let mut input_done = false;
    let mut output_done = false;
    {
        let leader = child.leader_exited();
        tokio::pin!(leader);
        loop {
            tokio::select! {
                biased;
                _ = stopped(stop) => return Ok(CleanupReason::Cancelled),
                frame = control.next() => {
                    cancelled_frame(frame?, key)?;
                    return Ok(CleanupReason::Cancelled);
                }
                result = &mut leader => {
                    result?;
                    break;
                }
                result = &mut input_pump, if !input_done => {
                    input_done = true;
                    result?;
                }
                result = &mut output_pump, if !output_done => {
                    output_done = true;
                    result?;
                }
            }
        }
    }

    // Keep the original process container while stopping remaining writers. On
    // Windows, close the owned console concurrently with this exact output pump;
    // waiting for EOF before starting ClosePseudoConsole can deadlock.
    child.terminate_container()?;
    #[cfg(windows)]
    child.begin_close()?;
    let _ = leader_notice.send(());
    if !output_done {
        tokio::select! {
            biased;
            _ = stopped(stop) => return Ok(CleanupReason::Cancelled),
            frame = control.next() => {
                cancelled_frame(frame?, key)?;
                return Ok(CleanupReason::Cancelled);
            }
            result = &mut output_pump => result?,
        }
    }
    Ok(CleanupReason::Completed)
}

fn pty_read_eof(error: &io::Error) -> bool {
    #[cfg(all(unix, not(target_os = "android")))]
    {
        // Linux PTY masters report EIO after the last slave closes. This
        // normalization is confined to a PTY read, never a socket or write.
        error.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error())
    }
    #[cfg(windows)]
    {
        let _ = error;
        false
    }
}
