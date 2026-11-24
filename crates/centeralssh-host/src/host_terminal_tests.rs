//! Real local socket and Unix PTY regressions for the explicit terminal mode.
//! Include only under cfg(all(test, feature = "terminal", unix, not(target_os = "android"))).
//! These do not qualify a compositor, desktop widget, remote transport, or Windows ConPTY.

use super::*;
use centeral_sdk::terminal_stream::{self, ClientFrame, ServerFrame, TerminalSize, VERSION};
use std::future::Future;
use tokio::io::AsyncWriteExt;

const SCENARIO_LIMIT: Duration = Duration::from_secs(20);
const CLEANUP_LIMIT: Duration = Duration::from_secs(20);
const MAX_TRANSCRIPT_BYTES: usize = 64 * 1024;
const FIRST_SIZE: TerminalSize = TerminalSize {
    columns: 96,
    rows: 31,
};
const SECOND_SIZE: TerminalSize = TerminalSize {
    columns: 41,
    rows: 12,
};

struct Session {
    control: TcpStream,
    data: TcpStream,
    id: String,
    attempt: String,
}

impl Session {
    async fn attach(endpoint: &HostEndpoint) -> io::Result<Self> {
        let id = "terminal-flow".to_string();
        let attempt = ControlCapability::generate()?.to_hex();
        let mut control = TcpStream::connect(("127.0.0.1", endpoint.port)).await?;
        control.set_nodelay(true)?;
        host_control::write_control_frame(
            &mut control,
            &ControlFrame::Begin {
                version: host_control::CONTROL_VERSION,
                session_id: id.clone(),
                attempt: attempt.clone(),
                capability: endpoint.capability.clone(),
                local_echo: false,
            },
        )
        .await?;
        let (port, token) = match host_control::read_control_frame(&mut control).await? {
            Some(ControlFrame::ReadyData {
                version: host_control::CONTROL_VERSION,
                session_id,
                attempt: actual,
                port,
                token,
            }) if session_id == id && actual == attempt => (port, token),
            frame => {
                return Err(io::Error::other(format!(
                    "expected owned ReadyData, got {frame:?}"
                )));
            }
        };
        let mut data = TcpStream::connect(("127.0.0.1", port)).await?;
        data.set_nodelay(true)?;
        data.write_all(token.as_bytes()).await?;
        host_control::write_control_frame(
            &mut control,
            &ControlFrame::Start {
                session_id: id.clone(),
                attempt: attempt.clone(),
            },
        )
        .await?;
        match host_control::read_control_frame(&mut control).await? {
            Some(ControlFrame::Started {
                session_id,
                attempt: actual,
            }) if session_id == id && actual == attempt => {}
            frame => {
                return Err(io::Error::other(format!(
                    "expected owned Started, got {frame:?}"
                )));
            }
        }
        Ok(Self {
            control,
            data,
            id,
            attempt,
        })
    }

    async fn negotiate(&mut self, size: TerminalSize) -> io::Result<()> {
        terminal_stream::write_client_frame(
            &mut self.data,
            &ClientFrame::Hello {
                version: VERSION,
                size,
            },
        )
        .await?;
        match terminal_stream::read_server_frame(&mut self.data).await? {
            Some(ServerFrame::Ready {
                version: VERSION,
                size: actual,
            }) if actual == size => Ok(()),
            frame => Err(io::Error::other(format!(
                "expected matching terminal Ready, got {frame:?}"
            ))),
        }
    }

    async fn send(&mut self, frame: ClientFrame) -> io::Result<()> {
        terminal_stream::write_client_frame(&mut self.data, &frame).await
    }

    async fn cancel(&mut self) -> io::Result<()> {
        host_control::write_control_frame(
            &mut self.control,
            &ControlFrame::Cancel {
                session_id: self.id.clone(),
                attempt: self.attempt.clone(),
            },
        )
        .await
    }

    async fn cleanup(&mut self) -> io::Result<(CleanupReason, Option<String>)> {
        let result = match host_control::read_control_frame(&mut self.control).await? {
            Some(ControlFrame::CleanupComplete {
                session_id,
                attempt,
                reason,
                error,
            }) if session_id == self.id && attempt == self.attempt => (reason, error),
            frame => {
                return Err(io::Error::other(format!(
                    "expected owned CleanupComplete, got {frame:?}"
                )));
            }
        };
        if host_control::read_control_frame(&mut self.control)
            .await?
            .is_some()
        {
            return Err(io::Error::other(
                "control session did not end after CleanupComplete",
            ));
        }
        Ok(result)
    }

    async fn read_line(&mut self, transcript: &mut Vec<u8>, expected: &[u8]) -> io::Result<()> {
        while !contains_line(transcript, expected) {
            match terminal_stream::read_server_frame(&mut self.data).await? {
                Some(ServerFrame::Output(bytes)) => append(transcript, &bytes)?,
                frame => {
                    return Err(io::Error::other(format!(
                        "expected terminal output before marker, got {frame:?}"
                    )));
                }
            }
        }
        Ok(())
    }

    async fn read_exit(&mut self, transcript: &mut Vec<u8>) -> io::Result<Option<i32>> {
        loop {
            match terminal_stream::read_server_frame(&mut self.data).await? {
                Some(ServerFrame::Output(bytes)) => append(transcript, &bytes)?,
                Some(ServerFrame::Exited { code }) => {
                    if terminal_stream::read_server_frame(&mut self.data)
                        .await?
                        .is_some()
                    {
                        return Err(io::Error::other("terminal data continued after Exited"));
                    }
                    return Ok(code);
                }
                frame => {
                    return Err(io::Error::other(format!(
                        "expected terminal output or Exited, got {frame:?}"
                    )));
                }
            }
        }
    }

    async fn read_cancelled_end(&mut self) -> io::Result<()> {
        let mut discarded = Vec::new();
        loop {
            match terminal_stream::read_server_frame(&mut self.data).await? {
                None => return Ok(()),
                Some(ServerFrame::Output(bytes)) => append(&mut discarded, &bytes)?,
                frame => {
                    return Err(io::Error::other(format!(
                        "unexpected frame after cancellation: {frame:?}"
                    )));
                }
            }
        }
    }
}

fn append(transcript: &mut Vec<u8>, bytes: &[u8]) -> io::Result<()> {
    if transcript.len().saturating_add(bytes.len()) > MAX_TRANSCRIPT_BYTES {
        return Err(io::Error::other(
            "fixture transcript exceeded its fixed bound",
        ));
    }
    transcript.extend_from_slice(bytes);
    Ok(())
}

fn contains_line(transcript: &[u8], expected: &[u8]) -> bool {
    transcript
        .split_inclusive(|byte| *byte == b'\n')
        .filter_map(|line| line.strip_suffix(b"\n"))
        .any(|line| line.strip_suffix(b"\r").unwrap_or(line) == expected)
}

fn require(condition: bool, description: &str) -> io::Result<()> {
    if condition {
        Ok(())
    } else {
        Err(io::Error::other(description.to_string()))
    }
}

fn fixture() -> HostConfig {
    fixture_with_script(None)
}

fn fixture_with_script(script: Option<&str>) -> HostConfig {
    // A fresh child environment excludes BASH_ENV, imported functions, and shell
    // option exports without changing the test runner's process-wide environment.
    let env = ["/usr/bin/env", "/bin/env"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .expect("Unix PTY integration tests require the existing env utility");
    let bash = ["/bin/bash", "/usr/bin/bash"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .expect("Unix PTY integration tests require the existing Bash fixture");
    let stty = ["/usr/bin/stty", "/bin/stty"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .expect("Unix PTY integration tests require the existing stty utility");
    let script = script.unwrap_or(
        r#"
test -t 0 && test -t 1 && test -t 2 || exit 71
"$1" -echo || exit 72
printf 'PTY_READY\n'
IFS= read -r -t 15 first || exit 73
printf 'FIRST:%s\n' "$first"
printf 'STDERR:%s\n' "$first" >&2
printf 'SIZE:'
"$1" size || exit 74
IFS= read -r -t 15 second || exit 75
printf 'SECOND:%s\n' "$second"
printf 'SIZE:'
"$1" size || exit 76
printf 'FINAL_OUTPUT\n'
exit 23
"#,
    );
    HostConfig::local_command(
        env,
        vec![
            "-i".into(),
            "PATH=/usr/bin:/bin".into(),
            "TERM=xterm-256color".into(),
            "CENTERALSSH=1".into(),
            bash.into_os_string(),
            "--noprofile".into(),
            "--norc".into(),
            "-c".into(),
            script.into(),
            "centeral-terminal-fixture".into(),
            stty.into_os_string(),
        ],
        None,
    )
}

/// A scenario owns both sockets. On deadline, cancellation permanently drops
/// those sockets before shutdown; no partially read frame is retried.
/// Cleanup's deadline is observed without dropping its future. If cleanup cannot
/// settle, this test remains blocked with its owner retained, never a false pass.
async fn run_owned<T, F, Fut>(exercise: F) -> T
where
    T: std::fmt::Debug,
    F: FnOnce(HostEndpoint) -> Fut,
    Fut: Future<Output = io::Result<T>>,
{
    run_owned_with_config(fixture(), exercise).await
}

async fn run_owned_with_config<T, F, Fut>(config: HostConfig, exercise: F) -> T
where
    T: std::fmt::Debug,
    F: FnOnce(HostEndpoint) -> Fut,
    Fut: Future<Output = io::Result<T>>,
{
    let host = Host::start_terminal(config).await.unwrap();
    let endpoint = host.endpoint();
    let port = endpoint.port;
    let completion = host.completion();
    let scenario = tokio::time::timeout(SCENARIO_LIMIT, exercise(endpoint)).await;

    let shutdown = host.shutdown();
    tokio::pin!(shutdown);
    let (cleanup_timed_out, cleanup) =
        match tokio::time::timeout(CLEANUP_LIMIT, &mut shutdown).await {
            Ok(result) => (false, result),
            Err(_) => (true, shutdown.await),
        };
    // No assertions run while the host's process/session task is still owned.
    assert!(
        !cleanup_timed_out,
        "cleanup exceeded its deadline; scenario={scenario:?}; cleanup={cleanup:?}"
    );
    assert!(
        cleanup.is_ok(),
        "scenario={scenario:?}; cleanup={cleanup:?}"
    );
    assert_eq!(*completion.borrow(), Some(Ok(())));
    assert!(
        TcpStream::connect(("127.0.0.1", port)).await.is_err(),
        "the joined host must no longer accept sessions"
    );
    scenario
        .expect("terminal scenario exceeded its deadline")
        .expect("terminal scenario failed")
}

// This branch tests the actual Unsupported startup contract, not a PTY pass.
async fn native_terminal_available() -> bool {
    #[cfg(target_os = "macos")]
    match pty_process::check_available() {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::Unsupported => {
            let config = HostConfig::local_command(
                PathBuf::from("/centeral-test-no-terminal-command"),
                Vec::new(),
                None,
            );
            match Host::start_terminal(config).await {
                Err(actual) => assert_eq!(actual.kind(), io::ErrorKind::Unsupported),
                Ok(host) => {
                    let cleanup = host.shutdown().await;
                    panic!("unsupported backend created a host; cleanup={cleanup:?}");
                }
            }
            eprintln!(
                "macOS terminal API unavailable: startup rejected; PTY scenario not executed"
            );
            false
        }
        Err(error) => panic!("macOS terminal preflight failed: {error}"),
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

#[tokio::test]
async fn terminal_negotiates_actual_tty_resize_input_output_and_exit() {
    if !native_terminal_available().await {
        return;
    }
    let transcript = run_owned(|endpoint| async move {
        let mut session = Session::attach(&endpoint).await?;
        session.negotiate(FIRST_SIZE).await?;
        let mut transcript = Vec::new();
        session.read_line(&mut transcript, b"PTY_READY").await?;
        session
            .send(ClientFrame::Input(b"first-value\n".to_vec()))
            .await?;
        session.read_line(&mut transcript, b"SIZE:31 96").await?;
        session.send(ClientFrame::Resize(SECOND_SIZE)).await?;
        // Resize and this input use one ordered frame writer. stty executes only
        // after the fixture receives the subsequent input, establishing ordering.
        session
            .send(ClientFrame::Input(b"second-value\n".to_vec()))
            .await?;
        let code = session.read_exit(&mut transcript).await?;
        require(
            code == Some(23),
            "terminal exit code was not the fixture's exact code",
        )?;
        for marker in [
            b"FIRST:first-value".as_slice(),
            b"STDERR:first-value",
            b"SECOND:second-value",
            b"SIZE:12 41",
            b"FINAL_OUTPUT",
        ] {
            require(
                contains_line(&transcript, marker),
                "terminal transcript omitted an expected complete output line",
            )?;
        }
        let (reason, error) = session.cleanup().await?;
        require(
            reason == CleanupReason::Completed && error.is_none(),
            "normal terminal exit did not report completed cleanup",
        )?;
        Ok(transcript)
    })
    .await;
    assert!(!transcript.is_empty());
}

#[tokio::test]
async fn terminal_requires_hello_before_accepting_input() {
    if !native_terminal_available().await {
        return;
    }
    run_owned(|endpoint| async move {
        let mut session = Session::attach(&endpoint).await?;
        session
            .send(ClientFrame::Input(b"first-value\n".to_vec()))
            .await?;
        let (reason, error) = session.cleanup().await?;
        require(
            reason == CleanupReason::Cancelled,
            "missing Hello was not rejected",
        )?;
        require(
            error
                .as_deref()
                .is_some_and(|value| value.contains("supported Hello")),
            "missing Hello did not retain its negotiation error",
        )?;
        require(
            terminal_stream::read_server_frame(&mut session.data)
                .await?
                .is_none(),
            "terminal emitted data without completing Hello/Ready",
        )?;
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn terminal_rejects_a_second_hello_and_joins_its_shell() {
    if !native_terminal_available().await {
        return;
    }
    run_owned(|endpoint| async move {
        let mut session = Session::attach(&endpoint).await?;
        session.negotiate(FIRST_SIZE).await?;
        let mut transcript = Vec::new();
        session.read_line(&mut transcript, b"PTY_READY").await?;
        session
            .send(ClientFrame::Hello {
                version: VERSION,
                size: SECOND_SIZE,
            })
            .await?;
        let (reason, error) = session.cleanup().await?;
        require(
            reason == CleanupReason::Cancelled,
            "second Hello was not rejected",
        )?;
        require(
            error
                .as_deref()
                .is_some_and(|value| value.contains("cannot repeat")),
            "second Hello did not retain its sequence error",
        )?;
        session.read_cancelled_end().await?;
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn explicit_control_cancel_closes_a_waiting_terminal_and_joins_host() {
    if !native_terminal_available().await {
        return;
    }
    run_owned(|endpoint| async move {
        let mut session = Session::attach(&endpoint).await?;
        session.negotiate(FIRST_SIZE).await?;
        let mut transcript = Vec::new();
        session.read_line(&mut transcript, b"PTY_READY").await?;
        session.cancel().await?;
        let (reason, error) = session.cleanup().await?;
        require(
            reason == CleanupReason::Cancelled && error.is_none(),
            "explicit Cancel did not report clean cancellation",
        )?;
        session.read_cancelled_end().await?;
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn configured_end_input_keeps_later_input_and_resize_available() {
    if !native_terminal_available().await {
        return;
    }
    let config = fixture_with_script(Some(
        r#"
test -t 0 && test -t 1 && test -t 2 || exit 71
"$1" -echo icanon eof '^E' || exit 72
printf 'EOF_READY\n'
if IFS= read -r -t 15 before_eof; then
    exit 73
else
    eof_status=$?
fi
test "$eof_status" -eq 1 && test -z "$before_eof" || exit 74
printf 'EOF_OBSERVED\n'
IFS= read -r -t 15 after_eof || exit 75
printf 'INPUT:%s\n' "$after_eof"
printf 'SIZE:'
"$1" size || exit 76
printf 'EOF_TAIL_OUT\n'
printf 'EOF_TAIL_ERR\n' >&2
exit 29
"#,
    ));
    run_owned_with_config(config, |endpoint| async move {
        let mut session = Session::attach(&endpoint).await?;
        session.negotiate(FIRST_SIZE).await?;
        let mut transcript = Vec::new();
        session.read_line(&mut transcript, b"EOF_READY").await?;
        // The fixture selected ^E, so a hardcoded ^D, injected newline, or
        // socket half-close cannot produce this successful EOF observation.
        session.send(ClientFrame::EndInput).await?;
        session.read_line(&mut transcript, b"EOF_OBSERVED").await?;
        // An EOF key is one terminal event. The same connection must still
        // process later window-size and input frames after that observation.
        session.send(ClientFrame::Resize(SECOND_SIZE)).await?;
        session
            .send(ClientFrame::Input(b"after-eof\n".to_vec()))
            .await?;
        let code = session.read_exit(&mut transcript).await?;
        require(
            code == Some(29),
            "configured EOF fixture did not return its exact exit code",
        )?;
        for marker in [
            b"INPUT:after-eof".as_slice(),
            b"SIZE:12 41",
            b"EOF_TAIL_OUT",
            b"EOF_TAIL_ERR",
        ] {
            require(
                contains_line(&transcript, marker),
                "configured EOF flow omitted a required complete output line",
            )?;
        }
        let (reason, error) = session.cleanup().await?;
        require(
            reason == CleanupReason::Completed && error.is_none(),
            "configured EOF flow did not report completed cleanup",
        )?;
        Ok(())
    })
    .await;
}
