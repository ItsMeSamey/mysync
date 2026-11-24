#![forbid(unsafe_code)]
//! One bounded, owned shell host shared by desktop and Android.
//! Endpoint capabilities are ephemeral runtime state, never publication preferences.
mod cleanup;
pub use cleanup::{CleanupFailure, CleanupPhase, CleanupStatus};
mod output;
mod process;
#[cfg(all(feature = "terminal", all(unix, not(target_os = "android"))))]
#[path = "unix_pty.rs"]
mod pty_process;
#[cfg(all(feature = "terminal", windows))]
#[path = "windows_pty.rs"]
mod pty_process;
#[cfg(all(
    feature = "terminal",
    any(windows, all(unix, not(target_os = "android")))
))]
mod terminal;
use centeral_sdk::host_control::{
    self, CleanupReason, ControlCapability, ControlFrame, HostEndpoint,
};
use output::forward_output;
use process::OwnedProcess;
use std::collections::HashSet;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};

const MAX_HOST_SESSIONS: usize = 32;
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(10);
const DESCENDANT_READ_WAIT: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub struct HostConfig {
    terminal: bool,
    program: PathBuf,
    arguments: Vec<OsString>,
    working_directory: Option<PathBuf>,
    #[cfg(all(unix, not(target_os = "android")))]
    system_shell: bool,
    #[cfg(windows)]
    windows_system_shell: bool,
}

impl HostConfig {
    /// Configure a command selected by the local application, never by a remote
    /// control frame. This also lets the existing test binary own its fixtures.
    pub fn local_command(
        program: PathBuf,
        arguments: Vec<OsString>,
        working_directory: Option<PathBuf>,
    ) -> Self {
        Self {
            terminal: false,
            program,
            arguments,
            working_directory,
            #[cfg(all(unix, not(target_os = "android")))]
            system_shell: false,
            #[cfg(windows)]
            windows_system_shell: false,
        }
    }

    pub fn system_shell(working_directory: Option<PathBuf>) -> Self {
        #[cfg(windows)]
        let (program, arguments) = (
            // ComSpec is trusted local host configuration, not remote input.
            // command() requires its absolute path and the adjacent utility.
            std::env::var_os("ComSpec")
                .map(PathBuf::from)
                .unwrap_or_default(),
            vec![OsString::from("/D"), OsString::from("/Q")],
        );
        #[cfg(target_os = "android")]
        let (program, arguments) = (PathBuf::from("/system/bin/sh"), vec![OsString::from("-i")]);
        #[cfg(all(unix, not(target_os = "android")))]
        let (program, arguments) = (
            std::env::var_os("SHELL")
                .map(PathBuf::from)
                .filter(|p| p.is_file())
                .unwrap_or_else(|| {
                    if std::path::Path::new("/bin/bash").is_file() {
                        PathBuf::from("/bin/bash")
                    } else {
                        PathBuf::from("/bin/sh")
                    }
                }),
            vec![OsString::from("-i")],
        );
        Self {
            terminal: false,
            program,
            arguments,
            working_directory,
            #[cfg(all(unix, not(target_os = "android")))]
            system_shell: true,
            #[cfg(windows)]
            windows_system_shell: true,
        }
    }

    fn command(&self, _local_echo: bool) -> io::Result<Command> {
        let mut command = Command::new(&self.program);
        #[cfg(all(unix, not(target_os = "android")))]
        if _local_echo
            && self.system_shell
            && self.program.file_name().is_some_and(|name| name == "bash")
        {
            // The requesting terminal already displays and edits the input line.
            command.arg("--noediting");
        }
        command.args(&self.arguments);
        #[cfg(windows)]
        if self.windows_system_shell {
            if !self.program.is_absolute()
                || !self.program.is_file()
                || !self
                    .program
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.eq_ignore_ascii_case("cmd.exe"))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the Windows shell requires an absolute ComSpec path to cmd.exe",
                ));
            }
            let utility = self.program.with_file_name("chcp.com");
            let utility_text = utility.to_str().filter(|text| {
                !text.chars().any(|c| {
                    c.is_control()
                        || matches!(c, '"' | '%' | '!' | '^' | '&' | '|' | '<' | '>' | '(' | ')')
                })
            });
            let utility_text = utility_text
                .filter(|_| utility.is_absolute() && utility.is_file())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "the Windows shell requires a usable adjacent chcp.com path",
                    )
                })?;
            // /S removes the outer quote pair; raw_arg preserves cmd's own quoting.
            // The checked path is the only interpolation. No PATH/CWD lookup or
            // environment expansion is used, and failed setup exits before input.
            command.args(["/S", "/K"]);
            command.raw_arg(format!("\"\"{utility_text}\" 65001 >nul || exit /b 1\""));
        }
        if let Some(path) = &self.working_directory {
            command.current_dir(path);
        }
        Ok(command)
    }
}

pub struct Host {
    endpoint: HostEndpoint,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<io::Result<()>>>,
    completion: watch::Receiver<Option<Result<(), String>>>,
    cleanup_requests: watch::Sender<u64>,
    cleanup_status: watch::Receiver<CleanupStatus>,
    joined_result: Option<Result<(), String>>,
    join_failed: bool,
}

impl Host {
    /// Whether this build can host an interactive terminal with owned cleanup.
    /// Outgoing terminal connections and legacy pipe hosting are independent.
    pub const fn terminal_hosting_supported() -> bool {
        cfg!(all(
            feature = "terminal",
            any(windows, all(unix, not(target_os = "android")))
        ))
    }

    /// Start the explicitly negotiated, framed PTY mode. Legacy pipe-mode
    /// clients require a separate Host::start endpoint; there is no fallback.
    pub async fn start_terminal(mut config: HostConfig) -> io::Result<Self> {
        if !Self::terminal_hosting_supported() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this host was built without a desktop PTY backend",
            ));
        }
        // Resolve platform capability before any listener/capability is created.
        #[cfg(all(feature = "terminal", target_os = "macos"))]
        pty_process::check_available()?;
        config.terminal = true;
        Self::start(config).await
    }

    pub async fn start(config: HostConfig) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let endpoint = HostEndpoint {
            port: listener.local_addr()?.port(),
            capability: ControlCapability::generate()?,
        };
        let (stop, stopped) = watch::channel(false);
        let capability = endpoint.capability.clone();
        let (completed, completion) = watch::channel(None);
        let stop_signal = stop.clone();
        let (cleanup, cleanup_requests, cleanup_status) = cleanup::channel(stop.clone());
        let task = tokio::spawn(async move {
            let result = run_host(
                listener,
                capability,
                Arc::new(config),
                stop_signal,
                stopped,
                cleanup,
            )
            .await;
            let _ = completed.send(Some(
                result.as_ref().map(|_| ()).map_err(ToString::to_string),
            ));
            result
        });
        Ok(Self {
            endpoint,
            stop,
            task: Some(task),
            completion,
            cleanup_requests,
            cleanup_status,
            joined_result: None,
            join_failed: false,
        })
    }

    pub fn endpoint(&self) -> HostEndpoint {
        self.endpoint.clone()
    }

    /// Observe listener/session settlement without polling. The owner must still
    /// call shutdown to join its task and obtain the authoritative cleanup result.
    pub fn completion(&self) -> watch::Receiver<Option<Result<(), String>>> {
        self.completion.clone()
    }

    /// Observe cleanup failures without taking ownership away from this Host.
    /// Retrying remains pending until the concrete process and IO owners join.
    pub fn cleanup_status(&self) -> watch::Receiver<CleanupStatus> {
        self.cleanup_status.clone()
    }

    /// True only after this owner has joined the listener and every session task.
    /// A returned shutdown error alone does not establish this condition.
    pub fn is_joined(&self) -> bool {
        self.task.is_none()
            && !self.join_failed
            && self.cleanup_status.borrow().unresolved_error.is_none()
    }

    /// Close admission, request one cleanup retry, and retain ownership on error.
    /// Call again only for an explicit Retry Cleanup action. The caller must keep
    /// this Host until is_joined() is true, including after this future is canceled.
    pub async fn shutdown_retained(&mut self) -> io::Result<()> {
        let _ = self.stop.send(true);
        if self.task.is_none() {
            return self.joined_outcome();
        }
        let epoch = (*self.cleanup_requests.borrow())
            .checked_add(1)
            .ok_or_else(|| io::Error::other("terminal cleanup retry epoch exhausted"))?;
        self.cleanup_requests.send_replace(epoch);
        loop {
            let parked = self.cleanup_status.borrow_and_update().parked_error(epoch);
            // Poll join first, so a task that has already settled wins over a
            // retained diagnostic. Never take the handle before it has settled.
            let joined = tokio::select! {
                biased;
                result = self.task.as_mut().expect("unjoined host task") => Some(result),
                _ = std::future::ready(()), if parked.is_some() => {
                    return Err(io::Error::other(parked.expect("guarded parked error")));
                }
                changed = self.cleanup_status.changed() => {
                    if changed.is_err() {
                        Some(self.task.as_mut().expect("unjoined host task").await)
                    } else {
                        None
                    }
                }
            };
            if let Some(joined) = joined {
                self.task.take();
                let result = match joined {
                    Ok(result) => result,
                    Err(error) => {
                        self.join_failed = true;
                        Err(io::Error::other(format!(
                            "host task ended unexpectedly; resource cleanup is unconfirmed: {error}",
                        )))
                    }
                };
                self.joined_result = Some(result.as_ref().map(|_| ()).map_err(ToString::to_string));
                return result;
            }
        }
    }

    fn joined_outcome(&self) -> io::Result<()> {
        self.joined_result
            .as_ref()
            .expect("joined host stores its outcome")
            .as_ref()
            .map(|_| ())
            .map_err(|error| io::Error::other(error.clone()))
    }

    /// Close admission and await every owned session's process/pump cleanup.
    /// Retained PTY controllers use shutdown_retained so retry remains available.
    pub async fn shutdown(mut self) -> io::Result<()> {
        let _ = self.stop.send(true);
        match self.task.take() {
            Some(task) => task.await.map_err(io::Error::other)?,
            None => self.joined_outcome(),
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // The task remains owned by its runtime until it settles; it is never aborted
        // during a normal stop. Drop is a shutdown request, not a success acknowledgement.
        let _ = self.stop.send(true);
    }
}

async fn stopped(receiver: &mut watch::Receiver<bool>) {
    loop {
        if *receiver.borrow() {
            return;
        }
        if receiver.changed().await.is_err() {
            return;
        }
    }
}

async fn run_host(
    listener: TcpListener,
    capability: ControlCapability,
    config: Arc<HostConfig>,
    stop_signal: watch::Sender<bool>,
    mut stop: watch::Receiver<bool>,
    cleanup: cleanup::CleanupCoordinator,
) -> io::Result<()> {
    let attempts = Arc::new(Mutex::new(HashSet::new()));
    let mut sessions = JoinSet::new();
    let mut unresolved = None;
    loop {
        tokio::select! {
            biased;
            _ = stopped(&mut stop) => break,
            result = sessions.join_next(), if !sessions.is_empty() => {
                record_session_result(result.expect("nonempty session set"), &mut unresolved, &cleanup);
            }
            accepted = listener.accept() => {
                let (socket, _) = match accepted {
                    Ok(socket) => socket,
                    Err(error) => {
                        unresolved.get_or_insert_with(|| error.to_string());
                        let _ = stop_signal.send(true);
                        break;
                    }
                };
                // Reserve a bounded task slot before its first await/read or child spawn.
                if sessions.len() >= MAX_HOST_SESSIONS { drop(socket); continue; }
                let capability = capability.clone();
                let config = Arc::clone(&config);
                let attempts = Arc::clone(&attempts);
                let stop = stop.clone();
                let cleanup = cleanup.clone();
                sessions.spawn(async move { run_session(socket, capability, config, attempts, stop, cleanup).await });
            }
        }
    }
    drop(listener);
    while let Some(result) = sessions.join_next().await {
        record_session_result(result, &mut unresolved, &cleanup);
    }
    match unresolved {
        Some(error) => Err(io::Error::other(error)),
        None => Ok(()),
    }
}

fn record_session_result(
    result: Result<io::Result<()>, tokio::task::JoinError>,
    unresolved: &mut Option<String>,
    cleanup: &cleanup::CleanupCoordinator,
) {
    let error = match result {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(e.to_string()),
        Err(e) => Some(e.to_string()),
    };
    if let Some(error) = &error {
        cleanup.unresolved(error);
    }
    if unresolved.is_none() {
        *unresolved = error;
    }
}

type Attempts = Arc<Mutex<HashSet<(String, String)>>>;
struct AttemptGuard {
    attempts: Attempts,
    key: (String, String),
}
impl AttemptGuard {
    fn reserve(attempts: Attempts, key: (String, String)) -> io::Result<Self> {
        if !attempts
            .lock()
            .map_err(|_| io::Error::other("host admission lock failed"))?
            .insert(key.clone())
        {
            return Err(io::Error::other("this hosted attempt already has an owner"));
        }
        Ok(Self { attempts, key })
    }
}
impl Drop for AttemptGuard {
    fn drop(&mut self) {
        if let Ok(mut attempts) = self.attempts.lock() {
            attempts.remove(&self.key);
        }
    }
}

struct ControlReader {
    frames: mpsc::Receiver<io::Result<ControlFrame>>,
    task: JoinHandle<()>,
}
impl ControlReader {
    fn new(mut reader: tokio::net::tcp::OwnedReadHalf) -> Self {
        let (sender, frames) = mpsc::channel(1);
        let task = tokio::spawn(async move {
            loop {
                match host_control::read_control_frame(&mut reader).await {
                    Ok(Some(frame)) => {
                        if sender.send(Ok(frame)).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        let _ = sender.send(Err(error)).await;
                        break;
                    }
                }
            }
        });
        Self { frames, task }
    }
    async fn next(&mut self) -> io::Result<Option<ControlFrame>> {
        self.frames.recv().await.transpose()
    }
    async fn close(&mut self) {
        // The control socket is permanently closing, so cancelling an incomplete frame is safe.
        self.task.abort();
        let _ = (&mut self.task).await;
    }
}
impl Drop for ControlReader {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn same_identity(frame: &ControlFrame, key: &(String, String)) -> bool {
    frame.identity() == (key.0.as_str(), key.1.as_str())
}
fn cancelled_frame(frame: Option<ControlFrame>, key: &(String, String)) -> io::Result<()> {
    match frame {
        Some(frame @ ControlFrame::Cancel { .. }) if same_identity(&frame, key) => Ok(()),
        None => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected hosted-session control frame",
        )),
    }
}
async fn send_frame(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    frame: &ControlFrame,
) -> io::Result<()> {
    tokio::time::timeout(
        HANDSHAKE_LIMIT,
        host_control::write_control_frame(writer, frame),
    )
    .await
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "host control receiver stopped reading",
        )
    })?
}
fn bounded_error(error: &io::Error) -> String {
    let mut text = error.to_string();
    while text.len() > host_control::MAX_CONTROL_ERROR_BYTES {
        text.pop();
    }
    text
}

async fn run_session(
    socket: TcpStream,
    capability: ControlCapability,
    config: Arc<HostConfig>,
    attempts: Attempts,
    mut stop: watch::Receiver<bool>,
    _cleanup: cleanup::CleanupCoordinator,
) -> io::Result<()> {
    if let Err(error) = socket.set_nodelay(true) {
        // No reader task, process, or session reservation exists yet. The owned
        // socket closes synchronously; preserve the diagnostic without claiming
        // an unresolved process owner or blocking future host shutdown.
        drop(socket);
        _cleanup.settled(&bounded_error(&error));
        return Ok(());
    }
    let (read, mut write) = socket.into_split();
    let mut control = ControlReader::new(read);
    let begin = tokio::select! {
        biased;
        _ = stopped(&mut stop) => None,
        value = tokio::time::timeout(HANDSHAKE_LIMIT, control.next()) => value.ok().and_then(Result::ok).flatten(),
    };
    let Some(ControlFrame::Begin {
        version: host_control::CONTROL_VERSION,
        session_id,
        attempt,
        capability: presented,
        local_echo,
    }) = begin
    else {
        control.close().await;
        return Ok(());
    };
    if presented != capability {
        control.close().await;
        return Ok(());
    }
    let key = (session_id, attempt);
    let _reservation = match AttemptGuard::reserve(attempts, key.clone()) {
        Ok(reservation) => reservation,
        Err(_) => {
            control.close().await;
            return Ok(());
        }
    };
    let prepared = prepare_data(&mut control, &mut write, &key, &mut stop).await;
    let (reason, error, unresolved) = match prepared {
        #[cfg(all(
            feature = "terminal",
            any(windows, all(unix, not(target_os = "android")))
        ))]
        Ok(Some(data)) if config.terminal => {
            terminal::run(
                config,
                data,
                &mut control,
                &mut write,
                &key,
                &mut stop,
                _cleanup.session(&key),
            )
            .await
        }
        Ok(Some(data)) => {
            let spawning = async {
                let command = config
                    .command(local_echo)
                    .map_err(process::SpawnError::Settled)?;
                OwnedProcess::spawn(command).await
            };
            tokio::pin!(spawning);
            let spawned = tokio::select! {
                biased;
                _ = stopped(&mut stop) => None,
                frame = control.next() => { let _ = frame.and_then(|frame| cancelled_frame(frame, &key)); None },
                child = &mut spawning => Some(child),
            };
            match spawned {
                None => (CleanupReason::Cancelled, None, None),
                Some(Err(process::SpawnError::Settled(error))) => {
                    (CleanupReason::Cancelled, Some(bounded_error(&error)), None)
                }
                Some(Err(process::SpawnError::Unresolved(error))) => {
                    (CleanupReason::Cancelled, None, Some(bounded_error(&error)))
                }
                Some(Ok((mut child, output))) => {
                    let started = send_frame(
                        &mut write,
                        &ControlFrame::Started {
                            session_id: key.0.clone(),
                            attempt: key.1.clone(),
                        },
                    )
                    .await;
                    let outcome = match started {
                        Ok(()) => {
                            relay_session(&mut child, output, data, &mut control, &key, &mut stop)
                                .await
                        }
                        Err(error) => Err(error),
                    };
                    // This future is never selected against Cancel or host shutdown.
                    // Those events only choose the preceding relay outcome.
                    let cleanup = match child.terminate_container() {
                        Ok(()) => child.finish().await.map(|_| ()),
                        Err(error) => Err(error),
                    };
                    match cleanup {
                        Err(error) => {
                            let text = bounded_error(&error);
                            (CleanupReason::Cancelled, None, Some(text))
                        }
                        Ok(()) => match outcome {
                            Ok(reason) => (reason, None, None),
                            Err(error) => {
                                (CleanupReason::Cancelled, Some(bounded_error(&error)), None)
                            }
                        },
                    }
                }
            }
        }
        Ok(None) => (CleanupReason::Cancelled, None, None),
        Err(error) => (CleanupReason::Cancelled, Some(bounded_error(&error)), None),
    };
    // Closing without a receipt leaves the provider's cleanup unconfirmed.
    if unresolved.is_none() {
        let _ = send_frame(
            &mut write,
            &ControlFrame::CleanupComplete {
                session_id: key.0.clone(),
                attempt: key.1.clone(),
                reason,
                error,
            },
        )
        .await;
    }
    control.close().await;
    drop(write);
    match unresolved {
        Some(error) => Err(io::Error::other(error)),
        None => Ok(()),
    }
}

async fn prepare_data(
    control: &mut ControlReader,
    write: &mut tokio::net::tcp::OwnedWriteHalf,
    key: &(String, String),
    stop: &mut watch::Receiver<bool>,
) -> io::Result<Option<TcpStream>> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let token = ControlCapability::generate()?;
    send_frame(
        write,
        &ControlFrame::ReadyData {
            version: host_control::CONTROL_VERSION,
            session_id: key.0.clone(),
            attempt: key.1.clone(),
            port: listener.local_addr()?.port(),
            token: token.clone(),
        },
    )
    .await?;
    let attachment = async move {
        let (mut socket, _) = listener.accept().await?;
        socket.set_nodelay(true)?;
        let mut presented = [0; host_control::CAPABILITY_BYTES];
        socket.read_exact(&mut presented).await?;
        if &presented != token.as_bytes() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "invalid hosted data attachment",
            ));
        }
        Ok(socket)
    };
    tokio::pin!(attachment);
    let deadline = tokio::time::sleep(HANDSHAKE_LIMIT);
    tokio::pin!(deadline);
    let mut data = None;
    let mut start = false;
    while data.is_none() || !start {
        tokio::select! {
            biased;
            _ = stopped(stop) => return Ok(None),
            frame = control.next() => {
                match frame? {
                    Some(frame @ ControlFrame::Start { .. }) if !start && same_identity(&frame, key) => start = true,
                    frame => { cancelled_frame(frame, key)?; return Ok(None); }
                }
            }
            socket = &mut attachment, if data.is_none() => data = Some(socket?),
            _ = &mut deadline => return Err(io::Error::new(io::ErrorKind::TimedOut, "host data attachment timed out")),
        }
    }
    Ok(data)
}

async fn relay_session(
    child: &mut OwnedProcess,
    output: process::ShellOutput,
    data: TcpStream,
    control: &mut ControlReader,
    key: &(String, String),
    stop: &mut watch::Receiver<bool>,
) -> io::Result<CleanupReason> {
    let mut stdin = child.take_stdin()?;
    let (mut input, writer) = data.into_split();
    let input = async move {
        let result = tokio::io::copy(&mut input, &mut stdin).await;
        drop(stdin); // A normal data half-close delivers only child stdin EOF.
        result.map(|_| ())
    };
    let (exited, notice) = oneshot::channel();
    let output = forward_output(output, writer, notice, DESCENDANT_READ_WAIT);
    tokio::pin!(input, output);
    let mut input_done = false;
    let mut output_done = false;
    {
        let leader = child.leader_exited();
        tokio::pin!(leader);
        loop {
            tokio::select! {
                biased;
                _ = stopped(stop) => return Ok(CleanupReason::Cancelled),
                frame = control.next() => { cancelled_frame(frame?, key)?; return Ok(CleanupReason::Cancelled); }
                observed = &mut leader => { observed?; break; }
                result = &mut input, if !input_done => { input_done = true; result?; }
                result = &mut output, if !output_done => { output_done = true; result?; }
            }
        }
    }
    // Retain Unix leader authority / the Windows Job while stopping surviving writers.
    // Accepted pipe bytes are drained only after that, with the SAME output future/buffer.
    child.terminate_container()?;
    let _ = exited.send(());
    if !output_done {
        tokio::select! {
            biased;
            _ = stopped(stop) => return Ok(CleanupReason::Cancelled),
            frame = control.next() => { cancelled_frame(frame?, key)?; return Ok(CleanupReason::Cancelled); }
            result = &mut output => result?,
        }
    }
    Ok(CleanupReason::Completed)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod bash_configuration_tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    const PROMPT: &[u8] = b"CENTERAL_PROMPT> ";
    const COMMANDS: [&[u8]; 2] = [
        b"printf '\\nOUT:%s\\n' $((17*29))\n",
        b"printf '\\nERR:%s\\n' $((23*2)) >&2\n",
    ];

    async fn read_prompt(output: &mut process::ShellOutput, bytes: &mut Vec<u8>) -> io::Result<()> {
        let start = bytes.len();
        while !bytes[start..].ends_with(PROMPT) {
            if bytes.len() >= 64 * 1024 {
                return Err(io::Error::other("owned Bash did not reach its next prompt"));
            }
            bytes.push(output.read_u8().await?);
        }
        Ok(())
    }

    fn bash_fixture(system_shell: bool) -> (tempfile::TempDir, HostConfig) {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(".bashrc"),
            "printf 'STARTUP:%s\\n' 117\nPS1='CENTERAL_PROMPT> '\n",
        )
        .unwrap();
        let mut config = HostConfig::local_command(
            PathBuf::from("/bin/bash"),
            vec![OsString::from("-i")],
            Some(directory.path().to_path_buf()),
        );
        // Select a known fixture shell without mutating the process-wide SHELL.
        config.system_shell = system_shell;
        (directory, config)
    }

    async fn bash_transcript(config: &HostConfig, local_echo: bool) -> String {
        let mut command = config.command(local_echo).unwrap();
        command
            .env_clear()
            .env("HOME", config.working_directory.as_ref().unwrap())
            .env("PATH", "/usr/bin:/bin");
        let (mut child, mut output) = OwnedProcess::spawn(command).await.unwrap();
        let scenario = tokio::time::timeout(Duration::from_secs(20), async {
            let mut stdin = child.take_stdin()?;
            let mut bytes = Vec::new();
            read_prompt(&mut output, &mut bytes).await?;
            for input in COMMANDS {
                stdin.write_all(input).await?;
                read_prompt(&mut output, &mut bytes).await?;
            }
            stdin.shutdown().await?;
            drop(stdin);
            output.read_to_end(&mut bytes).await?;
            child.leader_exited().await?;
            Ok::<_, io::Error>(bytes)
        })
        .await;
        // Settle the owned child before any assertion, including on timeout or I/O failure.
        let termination = child.terminate_container();
        let cleanup = tokio::time::timeout(Duration::from_secs(20), child.finish()).await;
        assert!(
            termination.is_ok() && matches!(&cleanup, Ok(Ok(_))),
            "scenario={scenario:?}; termination={termination:?}; cleanup={cleanup:?}"
        );
        assert!(
            matches!(&scenario, Ok(Ok(_))),
            "scenario={scenario:?}; cleanup={cleanup:?}"
        );
        assert!(cleanup.unwrap().unwrap().success(), "scenario={scenario:?}");
        let text = String::from_utf8(scenario.unwrap().unwrap()).unwrap();
        for marker in ["STARTUP:117", "OUT:493", "ERR:46"] {
            assert_eq!(
                text.lines().filter(|line| line.trim() == marker).count(),
                1,
                "{text}"
            );
        }
        assert!(text.matches("CENTERAL_PROMPT> ").count() >= 3, "{text}");
        text
    }

    #[tokio::test]
    async fn managed_bash_echo_is_per_session_and_preserves_startup_commands_and_eof() {
        let (_directory, config) = bash_fixture(true);
        for local_echo in [false, true, false] {
            let text = bash_transcript(&config, local_echo).await;
            for command in COMMANDS {
                let command = std::str::from_utf8(command).unwrap().trim_end();
                let remote_echoes = text.matches(command).count();
                // The requested local display plus real remote display totals one copy.
                assert_eq!(remote_echoes + usize::from(local_echo), 1, "{text}");
            }
        }
    }

    #[tokio::test]
    async fn explicit_bash_command_keeps_its_echo_when_local_echo_is_requested() {
        let (_directory, config) = bash_fixture(false);
        let text = bash_transcript(&config, true).await;
        for command in COMMANDS {
            let command = std::str::from_utf8(command).unwrap().trim_end();
            assert_eq!(text.matches(command).count(), 1, "{text}");
        }
    }
}

#[cfg(all(test, any(unix, windows)))]
mod configuration_tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[cfg(windows)]
    #[tokio::test]
    async fn configuration_error_reports_failure_and_allows_clean_host_shutdown() {
        let mut config = HostConfig::system_shell(None);
        // A private configuration change avoids process-wide environment mutation.
        config.program = PathBuf::from("relative-cmd.exe");
        let host = Host::start(config).await.unwrap();
        let endpoint = host.endpoint();
        let completion = host.completion();
        let scenario = failed_start_frames(&endpoint).await;
        let shutdown = tokio::time::timeout(Duration::from_secs(20), host.shutdown()).await;
        assert!(shutdown.is_ok_and(|result| result.is_ok()));
        assert_eq!(*completion.borrow(), Some(Ok(())));
        let (first, end) = scenario.unwrap();
        assert!(
            matches!(
                first,
                Some(ControlFrame::CleanupComplete {
                    reason: CleanupReason::Cancelled,
                    error: Some(error),
                    ..
                }) if error.contains("absolute ComSpec path to cmd.exe")
            ),
            "configuration failure must report an error without a Started frame"
        );
        assert!(end.is_none(), "the failed control session must close");
        assert!(
            TcpStream::connect(("127.0.0.1", endpoint.port))
                .await
                .is_err()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ambiguous_spawn_failure_closes_control_without_a_cleanup_receipt() {
        // Force the real wrapped spawn to return an error without creating a
        // live child. Its error contract does not prove that cleanup is settled.
        let directory = tempfile::tempdir().unwrap();
        let config =
            HostConfig::local_command(directory.path().join("missing-shell"), Vec::new(), None);
        let host = Host::start(config).await.unwrap();
        let completion = host.completion();
        let scenario = failed_start_frames(&host.endpoint()).await;
        let shutdown = tokio::time::timeout(Duration::from_secs(20), host.shutdown()).await;
        let error = shutdown.unwrap().unwrap_err().to_string();
        assert_eq!(*completion.borrow(), Some(Err(error)));
        let (first, end) = scenario.unwrap();
        assert!(
            first.is_none() && end.is_none(),
            "expected EOF without a cleanup receipt"
        );
    }

    async fn failed_start_frames(
        endpoint: &HostEndpoint,
    ) -> io::Result<(Option<ControlFrame>, Option<ControlFrame>)> {
        let id = "configuration-error";
        let attempt = ControlCapability::generate()?.to_hex();
        tokio::time::timeout(Duration::from_secs(20), async {
            let mut control = TcpStream::connect(("127.0.0.1", endpoint.port)).await?;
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
            let (port, token) = match host_control::read_control_frame(&mut control).await? {
                Some(ControlFrame::ReadyData {
                    session_id,
                    attempt: actual,
                    port,
                    token,
                    ..
                }) if session_id == id && actual == attempt => (port, token),
                frame => {
                    return Err(io::Error::other(format!(
                        "expected ReadyData, got {frame:?}"
                    )));
                }
            };
            let mut data = TcpStream::connect(("127.0.0.1", port)).await?;
            data.write_all(token.as_bytes()).await?;
            host_control::write_control_frame(
                &mut control,
                &ControlFrame::Start {
                    session_id: id.into(),
                    attempt: attempt.clone(),
                },
            )
            .await?;
            let first = host_control::read_control_frame(&mut control).await?;
            if first
                .as_ref()
                .is_some_and(|frame| frame.identity() != (id, attempt.as_str()))
            {
                return Err(io::Error::other("unexpected control response identity"));
            }
            let end = host_control::read_control_frame(&mut control).await?;
            Ok::<_, io::Error>((first, end))
        })
        .await?
    }
}

#[cfg(all(test, feature = "terminal", unix, not(target_os = "android")))]
mod host_terminal_tests;

#[cfg(all(test, feature = "terminal", target_os = "macos"))]
mod macos_terminal_tests;
