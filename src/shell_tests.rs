use super::output::{forward_output, read_output};
use centeral_sdk::host_control::{
    self, CleanupReason, ControlCapability, ControlFrame, HostEndpoint,
};
use centeralssh_host::{Host, HostConfig};
use futures::FutureExt;
use std::future::Future;
use std::io;
use std::panic::AssertUnwindSafe;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

async fn host_case<T, F, Fut>(config: HostConfig, scenario: F) -> T
where
    F: FnOnce(HostEndpoint) -> Fut,
    Fut: Future<Output = io::Result<T>>,
{
    let host = Host::start(config).await.unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        AssertUnwindSafe(scenario(host.endpoint())).catch_unwind(),
    )
    .await;
    // Even an assertion failure or scenario timeout requests and JOINS cleanup
    // before unwinding this test's runtime or releasing its fixture directory.
    let cleanup = host.shutdown().await;
    assert!(cleanup.is_ok(), "owned host cleanup failed: {cleanup:?}");
    match result {
        Ok(Ok(result)) => result.unwrap(),
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(error) => panic!("owned host scenario timed out after cleanup: {error}"),
    }
}

struct Session {
    control: TcpStream,
    data: TcpStream,
    id: String,
    attempt: String,
}
async fn begin(
    endpoint: &HostEndpoint,
    id: &str,
) -> io::Result<(TcpStream, u16, ControlCapability, String)> {
    let mut control = TcpStream::connect(("127.0.0.1", endpoint.port)).await?;
    let attempt = ControlCapability::generate()?.to_hex();
    host_control::write_control_frame(
        &mut control,
        &ControlFrame::Begin {
            version: host_control::CONTROL_VERSION,
            session_id: id.into(),
            attempt: attempt.clone(),
            capability: endpoint.capability.clone(),
            local_echo: false,
        },
    )
    .await?;
    match host_control::read_control_frame(&mut control).await? {
        Some(ControlFrame::ReadyData {
            session_id,
            attempt: actual,
            port,
            token,
            ..
        }) if session_id == id && actual == attempt => Ok((control, port, token, attempt)),
        frame => Err(io::Error::other(format!(
            "expected exact ReadyData, got {frame:?}"
        ))),
    }
}
impl Session {
    async fn open(endpoint: &HostEndpoint, id: &str, start_first: bool) -> io::Result<Self> {
        let (mut control, port, token, attempt) = begin(endpoint, id).await?;
        let start = ControlFrame::Start {
            session_id: id.into(),
            attempt: attempt.clone(),
        };
        if start_first {
            host_control::write_control_frame(&mut control, &start).await?;
        }
        let mut data = TcpStream::connect(("127.0.0.1", port)).await?;
        data.write_all(token.as_bytes()).await?;
        if !start_first {
            host_control::write_control_frame(&mut control, &start).await?;
        }
        match host_control::read_control_frame(&mut control).await? {
            Some(ControlFrame::Started {
                session_id,
                attempt: actual,
            }) if session_id == id && actual == attempt => Ok(Self {
                control,
                data,
                id: id.into(),
                attempt,
            }),
            frame => Err(io::Error::other(format!(
                "expected exact Started, got {frame:?}"
            ))),
        }
    }
    async fn cleanup(&mut self, reason: CleanupReason) -> io::Result<()> {
        match host_control::read_control_frame(&mut self.control).await? {
            Some(ControlFrame::CleanupComplete {
                session_id,
                attempt,
                reason: actual,
                error: None,
            }) if session_id == self.id && attempt == self.attempt && actual == reason => Ok(()),
            frame => Err(io::Error::other(format!(
                "expected exact successful cleanup, got {frame:?}"
            ))),
        }
    }
    async fn cancel(&mut self) -> io::Result<()> {
        host_control::write_control_frame(
            &mut self.control,
            &ControlFrame::Cancel {
                session_id: self.id.clone(),
                attempt: self.attempt.clone(),
            },
        )
        .await?;
        self.cleanup(CleanupReason::Cancelled).await
    }
    async fn completed(&mut self) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.data.read_to_end(&mut bytes).await?;
        self.cleanup(CleanupReason::Completed).await?;
        Ok(bytes)
    }
}

#[cfg(unix)]
#[tokio::test]
async fn shell_owns_a_detached_session_and_exits_after_stdin_eof() {
    host_case(HostConfig::system_shell(None), |endpoint| async move {
        let mut session = Session::open(&endpoint, "detached", false).await?;
        session
            .data
            .write_all(
                b"printf 'OWNER_PID=%s\\n' \"$$\"; read token; printf 'DETACHED_SESSION_OK\\n'\n",
            )
            .await?;
        let mut prefix = Vec::new();
        let pid = loop {
            let byte = session.data.read_u8().await?;
            prefix.push(byte);
            if byte == b'\n' {
                let text = String::from_utf8_lossy(&prefix);
                if let Some(value) = text
                    .rsplit("OWNER_PID=")
                    .next()
                    .and_then(|s| s.trim().parse::<i32>().ok())
                {
                    break value;
                }
            }
            assert!(prefix.len() < 4096);
        };
        let pid = rustix::process::Pid::from_raw(pid).unwrap();
        assert_eq!(rustix::process::getsid(Some(pid))?, pid);
        session.data.write_all(b"continue\n").await?;
        session.data.shutdown().await?;
        let output = session.completed().await?;
        assert!(String::from_utf8_lossy(&output).contains("DETACHED_SESSION_OK"));
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn merged_output_preserves_write_order_and_reaches_eof_after_child_exit() {
    #[cfg(unix)]
    let (program, args, expected) = (
        "/bin/sh",
        vec![
            "-c",
            "printf '\\n' >&2; printf 'CENTERAL_OUT\\n'; printf 'E0\\n' >&2; printf 'O0\\n'; printf 'E1\\n' >&2; printf 'O1\\n'",
        ],
        b"\nCENTERAL_OUT\nE0\nO0\nE1\nO1\n".as_slice(),
    );
    #[cfg(windows)]
    let (program, args, expected) = (
        "cmd.exe",
        vec![
            "/D",
            "/Q",
            "/C",
            "1>&2 echo(&echo CENTERAL_OUT&1>&2 echo E0&echo O0&1>&2 echo E1&echo O1",
        ],
        b"\r\nCENTERAL_OUT\r\nE0\r\nO0\r\nE1\r\nO1\r\n".as_slice(),
    );
    host_case(
        HostConfig::local_command(
            program.into(),
            args.into_iter().map(Into::into).collect(),
            None,
        ),
        |endpoint| async move {
            let mut session = Session::open(&endpoint, "merged", false).await?;
            session.data.shutdown().await?;
            assert_eq!(session.completed().await?, expected);
            Ok(())
        },
    )
    .await;
}

#[tokio::test]
async fn command_stream_relays_stdout_stderr_and_finishes_after_input_eof() {
    host_case(HostConfig::system_shell(None), |endpoint| async move {
        let mut session = Session::open(&endpoint, "streams", false).await?;
        #[cfg(windows)]
        let command = b"echo CENTERAL_STDOUT\necho CENTERAL_STDERR 1>&2\nset CENTERAL_VALUE=42\necho(\necho CENTERAL_READY_%CENTERAL_VALUE%\n".as_slice();
        #[cfg(not(windows))]
        let command = b"printf 'CENTERAL_STDOUT\\n'; printf 'CENTERAL_STDERR\\n' >&2; printf '\\nCENTERAL_READY_%s\\n' 42\n".as_slice();
        session.data.write_all(command).await?;
        // The computed marker is absent from the command bytes, so shell echo
        // cannot satisfy this oracle. Stdin remains open until execution is seen.
        let mut output = Vec::new();
        loop {
            let byte = session.data.read_u8().await?;
            output.push(byte);
            assert!(output.len() <= 64 * 1024, "shell did not emit its ready marker");
            if byte == b'\n'
                && String::from_utf8_lossy(&output)
                    .lines()
                    .any(|line| line.trim() == "CENTERAL_READY_42")
            {
                break;
            }
        }
        #[cfg(windows)]
        let after_eof = b"set /p CENTERAL_EOF= & echo( & echo CENTERAL_TAIL_%CENTERAL_VALUE%\n".as_slice();
        #[cfg(not(windows))]
        let after_eof = b"read centeral_eof; printf '\\nCENTERAL_TAIL_%s\\n' 42\n".as_slice();
        session.data.write_all(after_eof).await?;
        session.data.shutdown().await?;
        // completed() drains output and checks the exact session's successful
        // CleanupComplete(Completed); input EOF must not discard its final tail.
        output.extend(session.completed().await?);
        let text = String::from_utf8_lossy(&output);
        assert!(
            text.contains("CENTERAL_STDOUT") && text.contains("CENTERAL_STDERR"),
            "{text}"
        );
        for marker in ["CENTERAL_READY_42", "CENTERAL_TAIL_42"] {
            assert_eq!(text.lines().filter(|line| line.trim() == marker).count(), 1, "{text}");
        }
        Ok(())
    })
    .await;
}

#[cfg(windows)]
#[tokio::test]
async fn windows_system_shell_round_trips_utf8_filenames() {
    const FILE_NAME: &str = "café-漢字.txt";
    const CONTENT: &str = "CENTERAL_UTF8_FILE_CONTENT";
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join(FILE_NAME), format!("{CONTENT}\r\n")).unwrap();
    host_case(
        HostConfig::system_shell(Some(directory.path().to_path_buf())),
        |endpoint| async move {
            let mut session = Session::open(&endpoint, "utf8-filenames", false).await?;
            // ASCII dir exercises shell output encoding; type must decode the
            // UTF-8 filename from stdin to find the file created through Rust.
            // The content marker is absent from the command bytes, so input echo
            // cannot satisfy the file-read oracle.
            // End any interactive cmd prompt before each output line.
            let command = format!("echo. & dir /b\r\necho. & type \"{FILE_NAME}\"\r\nexit\r\n");
            session.data.write_all(command.as_bytes()).await?;
            session.data.shutdown().await?;
            let output = String::from_utf8(session.completed().await?).map_err(io::Error::other)?;
            assert_eq!(
                output.lines().filter(|line| *line == FILE_NAME).count(),
                1,
                "{output}"
            );
            assert_eq!(
                output.lines().filter(|line| *line == CONTENT).count(),
                1,
                "{output}"
            );
            Ok(())
        },
    )
    .await;
}

#[tokio::test]
async fn stderr_larger_than_a_pipe_buffer_cannot_block_stdout_or_shell_exit() {
    host_case(HostConfig::system_shell(None), |endpoint| async move {
        let mut session = Session::open(&endpoint, "large-stderr", false).await?;
        #[cfg(windows)] let command = b"for /L %i in (1,1,8192) do @echo CENTERAL_ERRLINE 1>&2\r\necho CENTERAL_DONE\r\nexit\r\n".as_slice();
        #[cfg(not(windows))] let command = b"i=0; while [ $i -lt 8192 ]; do printf 'CENTERAL_ERRLINE\\n' >&2; i=$((i+1)); done; printf 'CENTERAL_DONE\\n'; exit\n".as_slice();
        session.data.write_all(command).await?; session.data.shutdown().await?;
        let output = session.completed().await?; let text = String::from_utf8_lossy(&output);
        assert!(text.contains("CENTERAL_DONE"));
        assert_eq!(text.lines().filter(|line| line.trim() == "CENTERAL_ERRLINE").count(), 8192);
        Ok(())
    }).await;
}

const FIXTURE_NAME: &str = "shell::tests::owned_host_subprocess_fixture";
struct Fixture {
    directory: tempfile::TempDir,
    leader: TcpListener,
    descendant: TcpListener,
    token: String,
}
impl Fixture {
    async fn new(read_stdin: bool) -> io::Result<Self> {
        let directory = tempfile::tempdir()?;
        let leader = TcpListener::bind(("127.0.0.1", 0)).await?;
        let descendant = TcpListener::bind(("127.0.0.1", 0)).await?;
        let token = ControlCapability::generate()?.to_hex();
        let child_directory = directory.path().join("descendant");
        std::fs::create_dir(&child_directory)?;
        for (path, mode, port) in [
            (directory.path(), "leader", leader.local_addr()?.port()),
            (
                child_directory.as_path(),
                "descendant",
                descendant.local_addr()?.port(),
            ),
        ] {
            std::fs::write(
                path.join("owned-host-fixture.json"),
                serde_json::json!({
                    "mode": mode, "port": port, "token": token, "read_stdin": read_stdin,
                })
                .to_string(),
            )?;
        }
        Ok(Self {
            directory,
            leader,
            descendant,
            token,
        })
    }
    fn config(&self) -> HostConfig {
        HostConfig::local_command(
            std::env::current_exe().unwrap(),
            ["--exact", FIXTURE_NAME, "--ignored", "--nocapture"]
                .into_iter()
                .map(Into::into)
                .collect(),
            Some(self.directory.path().canonicalize().unwrap()),
        )
    }
    async fn markers(&self) -> io::Result<(TcpStream, TcpStream)> {
        async fn accept(listener: &TcpListener, token: &str) -> io::Result<TcpStream> {
            let (mut socket, _) = listener.accept().await?;
            let mut proof = [0; 64];
            socket.read_exact(&mut proof).await?;
            assert_eq!(&proof, token.as_bytes());
            Ok(socket)
        }
        let leader = accept(&self.leader, &self.token).await?;
        let descendant = accept(&self.descendant, &self.token).await?;
        Ok((leader, descendant))
    }
}

/// Fixture only: real parent regressions launch this same test binary in an owned
/// private directory. It is not an independently passed qualification test.
#[test]
#[ignore = "owned subprocess fixture; exercised by hosted lifecycle parent tests"]
#[expect(
    clippy::zombie_processes,
    reason = "The parent deliberately exits first; the real host owns and settles this fixture descendant"
)]
fn owned_host_subprocess_fixture() {
    use std::io::{Read, Write};
    let path = std::env::current_dir().unwrap();
    let value: serde_json::Value = serde_json::from_slice(
        &std::fs::read(path.join("owned-host-fixture.json"))
            .expect("owned fixture context required"),
    )
    .unwrap();
    let token = value["token"].as_str().unwrap();
    ControlCapability::from_hex(token).expect("owned fixture token required");
    let port = u16::try_from(value["port"].as_u64().unwrap()).unwrap();
    let mut marker = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    marker
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    marker.write_all(token.as_bytes()).unwrap();
    if value["mode"] == "descendant" {
        let mut release = [0];
        // The parent keeps its end OPEN: EOF on that end is evidence that host
        // cleanup ended this process, not that the test politely released it.
        let _ = marker.read_exact(&mut release);
        return;
    }
    assert_eq!(value["mode"], "leader");
    let _descendant = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", FIXTURE_NAME, "--ignored", "--nocapture"])
        .current_dir(path.join("descendant"))
        .stdin(std::process::Stdio::null())
        .spawn()
        .unwrap();
    if value["read_stdin"] == true {
        let mut input = Vec::new();
        std::io::stdin().read_to_end(&mut input).unwrap();
        marker.write_all(b"E").unwrap();
    }
    let mut command = [0];
    marker.read_exact(&mut command).unwrap();
    assert_eq!(command, [b'X']);
    std::io::stdout()
        .write_all(b"OWNED_ACCEPTED_TAIL\n")
        .unwrap();
    std::io::stdout().flush().unwrap();
    // Return without waiting for the descendant: host owns its group/Job.
}

async fn marker_eof(marker: &mut TcpStream) -> io::Result<()> {
    let mut byte = [0];
    assert_eq!(marker.read(&mut byte).await?, 0);
    Ok(())
}

#[tokio::test]
async fn hosted_cancel_settles_silent_leader_and_descendant_after_stdin_eof() {
    let fixture = Fixture::new(true).await.unwrap();
    let fixture = &fixture;
    host_case(fixture.config(), |endpoint| async move {
        let mut session = Session::open(&endpoint, "half-close", false).await?;
        let (mut leader, mut descendant) = fixture.markers().await?;
        session.data.shutdown().await?;
        assert_eq!(leader.read_u8().await?, b'E');
        // Leader and descendant stay silent/alive after stdin EOF; cancellation
        // travels independently of raw stdin and must settle both owned markers.
        session.cancel().await?;
        marker_eof(&mut leader).await?;
        marker_eof(&mut descendant).await?;
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn hosted_normal_exit_settles_descendant_and_preserves_tail() {
    let fixture = Fixture::new(false).await.unwrap();
    let fixture = &fixture;
    host_case(fixture.config(), |endpoint| async move {
        let mut session = Session::open(&endpoint, "normal-exit", true).await?;
        let (mut leader, mut descendant) = fixture.markers().await?;
        leader.write_all(b"X").await?;
        let bytes = session.completed().await?;
        assert!(
            bytes
                .windows(b"OWNED_ACCEPTED_TAIL\n".len())
                .any(|part| part == b"OWNED_ACCEPTED_TAIL\n")
        );
        marker_eof(&mut leader).await?;
        marker_eof(&mut descendant).await?;
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn hosted_cancel_with_pending_input_preserves_sibling() {
    let fixture = Fixture::new(false).await.unwrap();
    let fixture = &fixture;
    host_case(fixture.config(), |endpoint| async move {
        let mut first = Session::open(&endpoint, "first", false).await?;
        let (mut leader1, mut child1) = fixture.markers().await?;
        let mut second = Session::open(&endpoint, "second", false).await?;
        let (mut leader2, mut child2) = fixture.markers().await?;
        // The command never reads stdin. Queue input, then keep its write future
        // pending while the independent control socket cancels this session.
        // Fixed chunks bound memory; no kernel socket-buffer-size assumption.
        first.data.write_all(&[b'x'; 64 * 1024]).await?;
        let input = async {
            let chunk = [b'x'; 16 * 1024];
            for _ in 0..4096 {
                first.data.write_all(&chunk).await?;
            }
            Err::<(), _>(io::Error::other(
                "fixture unexpectedly accepted 64 MiB without reading",
            ))
        };
        let mut input = Box::pin(input);
        std::future::poll_fn(|context| {
            assert!(input.as_mut().poll(context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        host_control::write_control_frame(
            &mut first.control,
            &ControlFrame::Cancel {
                session_id: first.id.clone(),
                attempt: first.attempt.clone(),
            },
        )
        .await?;
        // Drop only the now-cancelled input operation, never a host cleanup wait.
        drop(input);
        first.cleanup(CleanupReason::Cancelled).await?;
        marker_eof(&mut leader1).await?;
        marker_eof(&mut child1).await?;
        leader2.write_all(b"X").await?;
        let output = second.completed().await?;
        assert!(String::from_utf8_lossy(&output).contains("OWNED_ACCEPTED_TAIL"));
        marker_eof(&mut leader2).await?;
        marker_eof(&mut child2).await?;
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn hosted_prestart_cancel_and_invalid_capability_never_start_a_child() {
    let fixture = Fixture::new(false).await.unwrap();
    let fixture = &fixture;
    host_case(fixture.config(), |endpoint| async move {
        let (mut control, _port, _token, attempt) = begin(&endpoint, "prestart").await?;
        host_control::write_control_frame(
            &mut control,
            &ControlFrame::Cancel {
                session_id: "prestart".into(),
                attempt,
            },
        )
        .await?;
        assert!(matches!(
            host_control::read_control_frame(&mut control).await?,
            Some(ControlFrame::CleanupComplete {
                reason: CleanupReason::Cancelled,
                error: None,
                ..
            })
        ));
        let mut forged = endpoint.clone();
        forged.capability = ControlCapability::generate()?;
        let mut socket = TcpStream::connect(("127.0.0.1", endpoint.port)).await?;
        host_control::write_control_frame(
            &mut socket,
            &ControlFrame::Begin {
                version: host_control::CONTROL_VERSION,
                session_id: "bad-capability".into(),
                attempt: "owned-attempt".into(),
                capability: forged.capability,
                local_echo: false,
            },
        )
        .await?;
        assert!(
            host_control::read_control_frame(&mut socket)
                .await?
                .is_none()
        );
        let mut accept = Box::pin(fixture.leader.accept());
        assert_pending(accept.as_mut()).await;
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn hosted_shutdown_settles_live_session_and_rejects_new_admission() {
    let fixture = Fixture::new(false).await.unwrap();
    let host = Host::start(fixture.config()).await.unwrap();
    let completion = host.completion();
    let endpoint = host.endpoint();
    let scenario = AssertUnwindSafe(async {
        let session = Session::open(&endpoint, "shutdown", true).await?;
        let markers = fixture.markers().await?;
        Ok::<_, io::Error>((session, markers))
    })
    .catch_unwind();
    let result = tokio::time::timeout(Duration::from_secs(20), scenario).await;
    // Hold admitted sockets/markers through shutdown, including Start-before-data.
    let cleanup = host.shutdown().await;
    assert!(cleanup.is_ok(), "{cleanup:?}");
    assert_eq!(*completion.borrow(), Some(Ok(())));
    let (mut session, (mut leader, mut descendant)) = result.unwrap().unwrap().unwrap();
    session.cleanup(CleanupReason::Cancelled).await.unwrap();
    marker_eof(&mut leader).await.unwrap();
    marker_eof(&mut descendant).await.unwrap();
    assert!(
        TcpStream::connect(("127.0.0.1", endpoint.port))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn hosted_spawn_failure_never_acknowledges_successful_cleanup() {
    let directory = tempfile::tempdir().unwrap();
    let host = Host::start(HostConfig::local_command(
        directory.path().join("missing-owned-program"),
        Vec::new(),
        None,
    ))
    .await
    .unwrap();
    let completion = host.completion();
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        AssertUnwindSafe(async {
            let (mut control, port, token, attempt) =
                begin(&host.endpoint(), "spawn-failure").await?;
            let mut data = TcpStream::connect(("127.0.0.1", port)).await?;
            data.write_all(token.as_bytes()).await?;
            host_control::write_control_frame(
                &mut control,
                &ControlFrame::Start {
                    session_id: "spawn-failure".into(),
                    attempt,
                },
            )
            .await?;
            let frame = host_control::read_control_frame(&mut control).await?;
            assert!(
                frame.is_none(),
                "an unresolved wrapped spawn must close without a cleanup receipt"
            );
            Ok::<_, io::Error>(())
        })
        .catch_unwind(),
    )
    .await;
    let shutdown = host.shutdown().await;
    let error = shutdown
        .expect_err("spawn uncertainty is retained by host shutdown")
        .to_string();
    assert_eq!(*completion.borrow(), Some(Err(error)));
    result.unwrap().unwrap().unwrap();
}

async fn assert_pending<F: std::future::Future>(mut future: std::pin::Pin<&mut F>) {
    std::future::poll_fn(|context| {
        assert!(
            future.as_mut().poll(context).is_pending(),
            "operation must still be pending"
        );
        std::task::Poll::Ready(())
    })
    .await;
}

#[tokio::test]
async fn slow_output_reader_keeps_inflight_tail_and_eof_after_shell_exit() {
    let payload = (0..48 * 1024)
        .map(|index| (index % 251) as u8)
        .collect::<Vec<_>>();
    let (output, mut reader) = tokio::io::duplex(64);
    let (exited, notice) = oneshot::channel();
    let budget = Duration::from_millis(20);
    let mut relay = Box::pin(forward_output(payload.as_slice(), output, notice, budget));
    // The 64-byte sink cannot accept the first 16 KiB chunk without its reader.
    // Poll through that write before delivering the real child-exit notification.
    assert_pending(relay.as_mut()).await;
    exited.send(()).unwrap();
    assert_pending(relay.as_mut()).await;
    tokio::time::sleep(budget * 3).await;
    assert_pending(relay.as_mut()).await;
    let receive = async {
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        bytes
    };
    let (result, bytes) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(&mut relay, receive)
    })
    .await
    .expect("slow-reader relay must finish once the reader resumes");
    result.unwrap();
    assert_eq!(bytes, payload, "no partial chunk may be lost or restarted");
}

#[tokio::test]
async fn post_exit_read_budget_accumulates_pauses_and_preserves_ready_tail() {
    let (mut writer, mut input) = tokio::io::duplex(64);
    let (exited, notice) = oneshot::channel();
    exited.send(()).unwrap();
    let mut notice = Some(notice);
    let mut remaining = Duration::from_secs(10);
    let pause = Duration::from_millis(20);
    let mut buffer = [0; 64];
    for byte in *b"ab" {
        let previous = remaining;
        let mut read = Box::pin(read_output(
            &mut input,
            &mut buffer,
            &mut notice,
            &mut remaining,
        ));
        // An empty bounded pipe has reached Pending before each controlled pause.
        assert_pending(read.as_mut()).await;
        tokio::time::sleep(pause).await;
        writer.write_all(&[byte]).await.unwrap();
        assert_eq!(read.await.unwrap(), 1);
        assert_eq!(buffer[0], byte);
        assert!(notice.is_none(), "the exit signal must be consumed once");
        assert!(
            remaining <= previous.saturating_sub(pause),
            "each read wait consumes the retained budget"
        );
    }
    // Exhausted idle allowance must not discard already-ready bytes or EOF.
    remaining = Duration::ZERO;
    writer.write_all(b"ready tail").await.unwrap();
    drop(writer);
    let count = read_output(&mut input, &mut buffer, &mut notice, &mut remaining)
        .await
        .unwrap();
    assert_eq!(&buffer[..count], b"ready tail");
    assert_eq!(
        read_output(&mut input, &mut buffer, &mut notice, &mut remaining)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn shell_exit_wakes_pending_pipe_read_and_bounds_retained_writer() {
    let (mut retained_writer, input) = tokio::io::duplex(64);
    let (output, mut reader) = tokio::io::duplex(64);
    let (exited, notice) = oneshot::channel();
    let mut relay = Box::pin(forward_output(
        input,
        output,
        notice,
        Duration::from_millis(20),
    ));
    // This read began while the shell was still running. A descendant-like
    // retained writer never closes it; notification must arm its read guard.
    assert_pending(relay.as_mut()).await;
    exited.send(()).unwrap();
    let error = tokio::time::timeout(Duration::from_secs(5), &mut relay)
        .await
        .expect("an inherited idle pipe must not stay open indefinitely")
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    drop(relay);
    assert_eq!(
        retained_writer.write_all(b"late").await.unwrap_err().kind(),
        std::io::ErrorKind::BrokenPipe
    );
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.unwrap();
    assert!(bytes.is_empty());
}

#[tokio::test]
async fn output_disconnect_or_cancellation_releases_owned_streams() {
    for disconnect in [false, true] {
        let (mut source, input) = tokio::io::duplex(64);
        source.write_all(b"owned output tail").await.unwrap();
        let (output, mut reader) = tokio::io::duplex(1);
        let (exited, notice) = oneshot::channel();
        let mut relay = Box::pin(forward_output(
            input,
            output,
            notice,
            Duration::from_secs(2),
        ));
        assert_pending(relay.as_mut()).await;
        if disconnect {
            drop(reader);
            let error = tokio::time::timeout(Duration::from_secs(5), &mut relay)
                .await
                .expect("peer disconnect must release the accepted write")
                .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
            drop(relay);
        } else {
            drop(relay);
            let mut accepted_prefix = Vec::new();
            reader.read_to_end(&mut accepted_prefix).await.unwrap();
            assert_eq!(
                accepted_prefix, b"o",
                "explicit cancellation keeps only the already accepted prefix"
            );
        }
        assert!(
            exited.send(()).is_err(),
            "the relay must release its exit receiver"
        );
        assert_eq!(
            source.write_all(b"late").await.unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
    }
}

#[cfg(windows)]
#[tokio::test]
async fn hosted_job_preassignment_rejection_settles_suspended_child() {
    use process_wrap::tokio::{ChildWrapper, CommandWrap, JobObject, KillOnDrop};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    // A terminal safe wrapper deliberately withholds the process capability.
    // This exercises JobObject's pre-assignment admission-error path, not a
    // fabricated AssignProcessToJobObject error or a global Windows policy.
    #[derive(Debug)]
    struct NoProcessCapability {
        child: Arc<Mutex<Option<tokio::process::Child>>>,
        kill_requested: Arc<AtomicBool>,
    }
    impl ChildWrapper for NoProcessCapability {
        fn inner(&self) -> &dyn ChildWrapper {
            self
        }
        fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
            self
        }
        fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
            self
        }
        fn start_kill(&mut self) -> io::Result<()> {
            self.kill_requested.store(true, Ordering::SeqCst);
            self.child.lock().unwrap().as_mut().unwrap().start_kill()
        }
    }
    let fixture = Fixture::new(false).await.unwrap();
    let child = Arc::new(Mutex::new(None));
    let kill_requested = Arc::new(AtomicBool::new(false));
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", FIXTURE_NAME, "--ignored", "--nocapture"])
        .current_dir(fixture.directory.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut command = CommandWrap::from(command);
    command.wrap(KillOnDrop).wrap(JobObject);
    let result = command.spawn_with_child(|command| {
        *child.lock().unwrap() = Some(command.spawn()?);
        Ok(Box::new(NoProcessCapability {
            child: Arc::clone(&child),
            kill_requested: Arc::clone(&kill_requested),
        }))
    });
    drop(command);
    let mut child = child
        .lock()
        .unwrap()
        .take()
        .expect("the exact suspended child remains owned by this test");
    let waited = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    if !matches!(&waited, Ok(Ok(_))) {
        // Always clean up the retained HANDLE before reporting a failed oracle.
        child.kill().await.unwrap();
    }
    assert!(matches!(result, Err(ref error) if error.kind() == io::ErrorKind::Unsupported));
    assert!(kill_requested.load(Ordering::SeqCst));
    assert!(
        matches!(waited, Ok(Ok(_))),
        "admission failure must terminate the suspended child"
    );
    let mut accept = Box::pin(fixture.leader.accept());
    assert_pending(accept.as_mut()).await;
}

#[test]
fn host_completion_rejects_settled_and_closed_endpoint_reuse() {
    let endpoint = HostEndpoint {
        port: 1,
        capability: ControlCapability::generate().unwrap(),
    };
    for outcome in [Some(Ok(())), Some(Err("listener failed".into())), None] {
        let (sender, completion) = tokio::sync::watch::channel(None);
        assert_eq!(
            super::live_endpoint(endpoint.clone(), &completion).unwrap(),
            endpoint
        );
        if let Some(outcome) = outcome {
            let _ = sender.send_replace(Some(outcome));
            assert!(completion.has_changed().is_ok(), "sender is still alive");
            assert!(
                super::live_endpoint(endpoint.clone(), &completion).is_err(),
                "completion must reject reuse before its sender is dropped"
            );
        }
        drop(sender);
        let error = super::live_endpoint(endpoint.clone(), &completion).unwrap_err();
        assert!(
            !error.is_empty(),
            "a finished host must never return its old endpoint"
        );
    }
}

#[tokio::test]
async fn host_completion_wait_cancellation_keeps_the_recorded_failure() {
    let (sender, completion) = tokio::sync::watch::channel(None);
    // Dropping a pending observer owns neither the host nor its shutdown task.
    assert!(
        super::wait_for_completion(completion.clone())
            .now_or_never()
            .is_none()
    );
    assert!(super::completion_error(&completion).is_none());
    let mut waiting = Box::pin(super::wait_for_completion(completion.clone()));
    assert!(futures::poll!(waiting.as_mut()).is_pending());
    let _ = sender.send_replace(Some(Err("listener failed".into())));
    drop(sender);
    let error = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("CLI wait must wake when the host settles")
        .unwrap_err();
    assert!(error.contains("listener failed"));
    assert_eq!(
        super::completion_error(&completion).as_deref(),
        Some(error.as_str())
    );
}
