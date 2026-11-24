//! Include as `#[cfg(test)] #[path = "unix_pty_tests.rs"] mod tests;`
//! inside unix_pty.rs. These are real owned-process tests, not transport mocks.
//! Prepared only: no test here has been executed or represented as passing.
use super::*;
use std::ffi::OsString;
use std::future::Future;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const STEP_LIMIT: Duration = Duration::from_secs(5);
const INITIAL_SIZE: TerminalSize = TerminalSize {
    columns: 80,
    rows: 24,
};

fn command(script: &str) -> HostConfig {
    HostConfig::local_command(
        PathBuf::from("/bin/sh"),
        vec![OsString::from("-c"), OsString::from(script)],
        None,
    )
}

async fn bounded<T>(operation: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    tokio::time::timeout(STEP_LIMIT, operation)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "owned PTY fixture timed out"))?
}

fn is_pty_eof(error: &io::Error) -> bool {
    // This conversion is restricted to the owned PTY read path.
    let eio = io::Error::from(rustix::io::Errno::IO);
    error.raw_os_error() == eio.raw_os_error()
}

async fn read_through(
    reader: &mut pty_process::OwnedReadPty,
    marker: &[u8],
) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut buffer = [0_u8; 1024];
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "marker missing before PTY EOF",
            ));
        }
        output.extend_from_slice(&buffer[..count]);
        if output.windows(marker.len()).any(|window| window == marker) {
            return Ok(output);
        }
        if output.len() > 65536 {
            return Err(io::Error::other("owned PTY fixture exceeded output limit"));
        }
    }
}

async fn read_to_pty_eof(reader: &mut pty_process::OwnedReadPty) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut buffer = [0_u8; 1024];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => return Ok(output),
            Ok(count) => output.extend_from_slice(&buffer[..count]),
            Err(error) if is_pty_eof(&error) => return Ok(output),
            Err(error) => return Err(error),
        }
        if output.len() > 65536 {
            return Err(io::Error::other("owned PTY fixture exceeded output limit"));
        }
    }
}

// The unavailable branch must reject before creating a child. It is never
// recorded as successful PTY input/output or cleanup qualification.
async fn native_terminal_available() -> bool {
    #[cfg(target_os = "macos")]
    match check_available() {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::Unsupported => {
            let config = HostConfig::local_command(
                PathBuf::from("/centeral-test-no-terminal-command"),
                Vec::new(),
                None,
            );
            match OwnedPtyProcess::spawn(&config, INITIAL_SIZE) {
                Err(actual) => assert_eq!(actual.kind(), io::ErrorKind::Unsupported),
                Ok((mut process, io)) => {
                    let cleanup = process.finish(io).await;
                    panic!("unsupported backend created a child; cleanup={cleanup:?}");
                }
            }
            eprintln!(
                "macOS terminal API unavailable: child startup rejected; PTY scenario not executed"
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
async fn tty_resize_input_output_and_normal_exit_are_real() {
    if !native_terminal_available().await {
        return;
    }
    let config = command(
        "test -t 0 && test -t 1 && test -t 2 || exit 91; \
         stty -echo; printf 'CENTERAL_READY\\n'; \
         IFS= read -r line || exit 92; stty size; \
         printf 'PAYLOAD:%s\\n' \"$line\"; exit 7",
    );
    let (mut process, mut io) =
        OwnedPtyProcess::spawn(&config, INITIAL_SIZE).expect("spawn owned fixture");
    let observation = bounded(async {
        let mut output = read_through(&mut io.reader, b"CENTERAL_READY").await?;
        io.size.resize(TerminalSize {
            columns: 132,
            rows: 41,
        })?;
        io.writer.write_all(b"hello terminal\n").await?;
        process.leader_exited().await?;
        process.terminate_container()?;
        output.extend(read_to_pty_eof(&mut io.reader).await?);
        Ok(output)
    })
    .await;
    // Close and join even when observation failed. No assertion precedes cleanup.
    let cleanup = process.finish(io).await;
    let output = observation.expect("real terminal exchange");
    let status = cleanup.expect("owned shell joined");
    let output = String::from_utf8(output).expect("ASCII fixture");
    assert!(
        output.contains("41 132"),
        "resize did not reach the slave: {output:?}"
    );
    assert!(
        output.contains("PAYLOAD:hello terminal"),
        "input/output lost: {output:?}"
    );
    assert_eq!(
        status.code(),
        Some(7),
        "normal child status was replaced by cleanup"
    );
    assert_eq!(
        process
            .retry_finish()
            .await
            .expect("cached completion")
            .code(),
        Some(7)
    );
}

#[tokio::test]
async fn explicit_eof_uses_configured_terminal_key() {
    if !native_terminal_available().await {
        return;
    }
    let config = command(
        "stty -echo eof '^E'; printf 'CENTERAL_READY\\n'; \
         if IFS= read -r value; then exit 93; else printf 'CENTERAL_EOF\\n'; exit 0; fi",
    );
    let (mut process, mut io) =
        OwnedPtyProcess::spawn(&config, INITIAL_SIZE).expect("spawn EOF fixture");
    let observation = bounded(async {
        let mut output = read_through(&mut io.reader, b"CENTERAL_READY").await?;
        let eof = io.eof_byte()?;
        io.writer.write_all(&[eof]).await?;
        process.leader_exited().await?;
        process.terminate_container()?;
        output.extend(read_to_pty_eof(&mut io.reader).await?);
        Ok((eof, output))
    })
    .await;
    let cleanup = process.finish(io).await;
    let (eof, output) = observation.expect("configured EOF event");
    assert!(cleanup.expect("EOF fixture joined").success());
    assert_eq!(eof, 5, "must use current VEOF, not hard-coded Ctrl-D");
    assert!(
        output
            .windows(b"CENTERAL_EOF".len())
            .any(|bytes| bytes == b"CENTERAL_EOF")
    );
}

#[tokio::test]
async fn raw_terminal_rejects_semantic_eof_but_accepts_bytes() {
    if !native_terminal_available().await {
        return;
    }
    let config = command(
        "stty raw -echo; printf 'CENTERAL_READY\\n'; \
         IFS= read -r value; printf 'CENTERAL_RAW_DONE\\n'; exit 0",
    );
    let (mut process, mut io) =
        OwnedPtyProcess::spawn(&config, INITIAL_SIZE).expect("spawn raw fixture");
    let observation = bounded(async {
        read_through(&mut io.reader, b"CENTERAL_READY").await?;
        let eof_result = io.eof_byte().map_err(|error| error.kind());
        io.writer.write_all(b"done\n").await?;
        process.leader_exited().await?;
        process.terminate_container()?;
        let output = read_to_pty_eof(&mut io.reader).await?;
        Ok((eof_result, output))
    })
    .await;
    let cleanup = process.finish(io).await;
    let (eof_result, output) = observation.expect("raw-byte exchange");
    assert!(cleanup.expect("raw fixture joined").success());
    assert_eq!(eof_result, Err(io::ErrorKind::Unsupported));
    assert!(
        output
            .windows(b"CENTERAL_RAW_DONE".len())
            .any(|bytes| bytes == b"CENTERAL_RAW_DONE"),
        "the raw input consumer did not produce its completion output",
    );
}

#[tokio::test]
async fn failed_spawn_preserves_not_found_kind() {
    #[cfg(target_os = "macos")]
    let expected = match check_available() {
        Ok(()) => io::ErrorKind::NotFound,
        Err(error) => error.kind(),
    };
    #[cfg(not(target_os = "macos"))]
    let expected = io::ErrorKind::NotFound;
    let config = HostConfig::local_command(PathBuf::new(), Vec::new(), None);
    let result = OwnedPtyProcess::spawn(&config, INITIAL_SIZE);
    match result {
        Err(error) => assert_eq!(error.kind(), expected),
        Ok((mut process, io)) => {
            let cleanup = process.finish(io).await;
            panic!("empty executable unexpectedly spawned; cleanup: {cleanup:?}");
        }
    }
}

#[cfg(target_os = "linux")]
fn bash_command(fifo: &Path, completion: &Path, identity: &Path, background: bool) -> HostConfig {
    // This separate job uses only Bash builtins, so it creates no unobserved
    // sleep child. Readiness and the exit record come from the actual job.
    let job = r#"
reason=ERROR
fifo=$1
completion=$2
identity=$3
trap 'printf "%s\n" "$reason" > "$completion"' EXIT
trap 'reason=HUP; exit 0' HUP
trap 'reason=TERM; exit 0' TERM
exec 9<> "$fifo" || exit 2
pid=$BASHPID
IFS= read -r own_stat < "/proc/$pid/stat" || exit 3
fields=${own_stat##*) }
set -- $fields
start_time=${20}
printf '%s %s\n' "$pid" "$start_time" > "$identity" || exit 4
printf 'CENTERAL_JOB_READY\n'
if IFS= read -r -t 2 -u 9 value; then
    reason=UNEXPECTED_INPUT
else
    reason=SURVIVED
fi
exit 0
"#;
    let parent = if background {
        // The test releases this read only after the background job is ready.
        r#"/bin/bash --noprofile --norc -c "$1" centeral-owned-job "$2" "$3" "$4" & IFS= read -r release; exit 0"#
    } else {
        r#"/bin/bash --noprofile --norc -c "$1" centeral-owned-job "$2" "$3" "$4""#
    };
    HostConfig::local_command(
        PathBuf::from("/bin/bash"),
        vec![
            OsString::from("--noprofile"),
            OsString::from("--norc"),
            OsString::from("-i"),
            OsString::from("-c"),
            OsString::from(parent),
            OsString::from("centeral-owned-pty-fixture"),
            OsString::from(job),
            fifo.as_os_str().to_owned(),
            completion.as_os_str().to_owned(),
            identity.as_os_str().to_owned(),
        ],
        None,
    )
}

#[cfg(target_os = "linux")]
async fn read_job_completion(path: &Path) -> io::Result<String> {
    loop {
        match std::fs::read_to_string(path) {
            Ok(record) if record.ends_with('\n') => return Ok(record),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(target_os = "linux")]
fn process_start_state(pid: rustix::process::Pid) -> io::Result<(u64, char)> {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid.as_raw_nonzero()))?;
    let (_, tail) = stat
        .rsplit_once(") ")
        .ok_or_else(|| io::Error::other("invalid own helper stat"))?;
    let fields = tail.split_whitespace().collect::<Vec<_>>();
    let start = fields
        .get(19)
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| io::Error::other("own helper start identity missing"))?;
    let state = fields
        .first()
        .and_then(|value| value.chars().next())
        .ok_or_else(|| io::Error::other("own helper process state missing"))?;
    Ok((start, state))
}

#[cfg(target_os = "linux")]
fn capture_job_identity(path: &Path) -> io::Result<(OwnedFd, rustix::process::Pid, u64)> {
    let identity = std::fs::read_to_string(path)?;
    let mut fields = identity.split_whitespace();
    let pid = fields
        .next()
        .and_then(|value| value.parse::<i32>().ok())
        .and_then(rustix::process::Pid::from_raw)
        .ok_or_else(|| io::Error::other("own helper PID missing"))?;
    let start = fields
        .next()
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| io::Error::other("own helper start identity missing"))?;
    if fields.next().is_some() {
        return Err(io::Error::other("unexpected own helper identity fields"));
    }
    let fd = rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty())?;
    let (actual_start, state) = process_start_state(pid)?;
    if actual_start != start
        || matches!(state, 'Z' | 'X')
        || linux_session::pidfd_exited(fd.as_fd())?
    {
        return Err(io::Error::other(
            "own helper identity changed before cleanup admission",
        ));
    }
    eprintln!(
        "centeral_pty_helper_admitted pid={} start={start}",
        pid.as_raw_nonzero()
    );
    Ok((fd, pid, start))
}

#[cfg(target_os = "linux")]
async fn observe_original_helper_exit(
    identity: &(OwnedFd, rustix::process::Pid, u64),
) -> io::Result<&'static str> {
    let (fd, pid, start) = identity;
    while !linux_session::pidfd_exited(fd.as_fd())? {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let outcome = match process_start_state(*pid) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => "absent",
        Err(error) => return Err(error),
        Ok((current, _)) if current != *start => "original_absent_pid_reused",
        Ok((_, 'Z' | 'X')) => "exited_not_reaped_by_test",
        Ok(_) => {
            return Err(io::Error::other(
                "own helper still reports a live matching identity",
            ));
        }
    };
    eprintln!(
        "centeral_pty_helper_closed pid={} start={} pidfd_exited=true state={outcome}",
        pid.as_raw_nonzero(),
        start
    );
    Ok(outcome)
}

#[cfg(target_os = "linux")]
async fn assert_ordinary_job_handles_termination(background: bool) {
    let directory = tempfile::tempdir().expect("private fixture directory");
    let fifo = directory.path().join("job-input");
    let completion = directory.path().join("job-exit");
    let identity_path = directory.path().join("job-identity");
    let fifo_status = tokio::process::Command::new("/usr/bin/mkfifo")
        .arg(&fifo)
        .status()
        .await
        .expect("create private Linux fixture FIFO");
    assert!(fifo_status.success(), "private FIFO creation failed");
    let config = bash_command(&fifo, &completion, &identity_path, background);
    let mut helper_identity = None;
    let (mut process, mut io) =
        OwnedPtyProcess::spawn(&config, INITIAL_SIZE).expect("spawn owned Bash fixture");
    let observation = bounded(async {
        read_through(&mut io.reader, b"CENTERAL_JOB_READY").await?;
        helper_identity = Some(capture_job_identity(&identity_path)?);
        if completion.exists() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "ordinary job finished before cleanup was admitted",
            ));
        }
        if background {
            io.writer.write_all(b"\n").await?;
            process.leader_exited().await?;
        }
        Ok(())
    })
    .await;
    let cleanup = process.finish(io).await;
    // Observe the job's explicit exit-handler record. Its two-second builtin
    // read guarantees bounded fixture behavior even when cleanup is defective.
    // This is a functional termination observation, not an OS descendant reap.
    let job_completion = bounded(read_job_completion(&completion)).await;
    let helper_exit = match helper_identity.as_ref() {
        Some(identity) => bounded(observe_original_helper_exit(identity)).await,
        None => Err(io::Error::other("helper identity was not admitted")),
    };
    eprintln!(
        "centeral_pty_job_result background={background} completion={job_completion:?} exit={helper_exit:?}"
    );
    observation.expect("ordinary job became ready");
    cleanup.expect("own shell joined");
    let record = job_completion.expect("ordinary job completion was explicitly observed");
    helper_exit.expect("the original helper process exited or is absent");
    assert!(
        record == "HUP\n" || record == "TERM\n",
        "ordinary job did not handle cleanup termination: {record:?}",
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn foreground_job_handles_terminal_close() {
    assert_ordinary_job_handles_termination(false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn ordinary_background_job_handles_cleanup_after_normal_shell_exit() {
    // This is an intentional acceptance check, not an ignored/expected-failure
    // test. The current original-group-only design may fail here. Preserve that
    // result and keep this cleanup scope unqualified until actually repaired.
    assert_ordinary_job_handles_termination(true).await;
}
