use centeralssh_core::{HostRecord, ServiceOwner, SshEngine};
use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "centeralssh",
    version,
    about = "System shells between devices through Centeral",
    long_about = "Open the CenteralSSH desktop app with no arguments, or expose and connect to Centeral-authenticated system shells from the command line."
)]
struct Args {
    #[command(subcommand)]
    command: Option<CliCommand>,
}

#[derive(Debug, Subcommand)]
pub enum CliCommand {
    /// List system shells available through Centeral.
    Hosts {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// List system shells exposed by this device.
    Services {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the current Centeral account and device for an explicit ownership review.
    Owner,
    /// Bind one unchanged legacy service to the explicitly reviewed account and device.
    ConfirmOwner {
        service_id: String,
        #[arg(long)]
        account_id: String,
        #[arg(long)]
        device_id: String,
    },
    /// Expose this device's system shell and keep serving it.
    Expose {
        /// Human-readable shell name.
        #[arg(long, short)]
        name: Option<String>,
        /// Centeral group ID allowed to connect. Repeat as needed.
        #[arg(long = "group")]
        groups: Vec<String>,
    },
    /// Stop exposing a local service.
    Remove {
        /// Service ID shown by `centeralssh services`.
        service_id: String,
    },
    /// Publish configured shells and keep serving them.
    Serve,
    /// Connect this terminal to a remote system shell.
    Connect {
        /// Service ID or an exact host name.
        host: String,
        /// Require this account and device for an exact service ID.
        #[arg(long, requires = "device_id", allow_hyphen_values = true)]
        account_id: Option<String>,
        /// Require this device and account for an exact service ID.
        #[arg(long, requires = "account_id", allow_hyphen_values = true)]
        device_id: Option<String>,
        /// Require the local account used by the launching desktop app.
        #[arg(long, requires = "local_device_id", allow_hyphen_values = true)]
        local_account_id: Option<String>,
        /// Require the local device used by the launching desktop app.
        #[arg(long, requires = "local_account_id", allow_hyphen_values = true)]
        local_device_id: Option<String>,
        /// Use the same local Provider endpoint as the launching desktop app.
        #[arg(long, value_name = "PATH")]
        provider_endpoint: Option<std::path::PathBuf>,
        /// Keep errors visible in a terminal launched by the desktop app.
        #[arg(long, hide = true)]
        hold_on_error: bool,
    },
}

pub fn command() -> Option<CliCommand> {
    Args::parse().command
}

pub fn run(command: CliCommand) -> Result<std::process::ExitCode, String> {
    if let CliCommand::Connect {
        host,
        account_id,
        device_id,
        local_account_id,
        local_device_id,
        provider_endpoint,
        hold_on_error: true,
    } = &command
    {
        use std::io::IsTerminal;
        let executable = std::env::current_exe().map_err(|error| error.to_string())?;
        let mut child = terminal_connection_command(
            &executable,
            host,
            account_id.as_deref(),
            device_id.as_deref(),
            local_account_id.as_deref(),
            local_device_id.as_deref(),
            provider_endpoint.as_deref(),
        );
        // The ordinary connection owns stdin in its own process. Wait for that
        // process to exit before reading an acknowledgement; its input pump can
        // otherwise leave a thread blocked on the same terminal input.
        let status = child.status();
        let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
        return finish_terminal_connection(
            status,
            interactive,
            &mut std::io::stdin().lock(),
            &mut std::io::stderr().lock(),
            discard_pending_terminal_input,
            std::thread::sleep,
        );
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?
        .block_on(run_async(command))
        .map(|()| std::process::ExitCode::SUCCESS)
}

fn terminal_connection_command(
    executable: &std::path::Path,
    host: &str,
    account_id: Option<&str>,
    device_id: Option<&str>,
    local_account_id: Option<&str>,
    local_device_id: Option<&str>,
    provider_endpoint: Option<&std::path::Path>,
) -> std::process::Command {
    let mut command = std::process::Command::new(executable);
    command.arg("connect");
    if let Some(account) = account_id {
        command.args(["--account-id", account]);
    }
    if let Some(device) = device_id {
        command.args(["--device-id", device]);
    }
    if let Some(account) = local_account_id {
        command.args(["--local-account-id", account]);
    }
    if let Some(device) = local_device_id {
        command.args(["--local-device-id", device]);
    }
    if let Some(endpoint) = provider_endpoint {
        command.arg("--provider-endpoint").arg(endpoint);
    }
    // Deliberately omit --hold-on-error: only this supervisor waits for Enter.
    command.arg("--").arg(host);
    command
}

fn terminal_was_interrupted(status: &std::process::ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        matches!(status.signal(), Some(1 | 2 | 15))
    }
    #[cfg(not(unix))]
    {
        status.code() == Some(0xC000_013A_u32 as i32)
    }
}

const INPUT_RESET_FAILURE_HOLD: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(unix)]
fn discard_terminal_input(fd: impl std::os::fd::AsFd) -> std::io::Result<()> {
    rustix::termios::tcflush(fd, rustix::termios::QueueSelector::IFlush).map_err(Into::into)
}

#[cfg(unix)]
fn discard_pending_terminal_input() -> std::io::Result<()> {
    discard_terminal_input(std::io::stdin())
}

#[cfg(windows)]
fn discard_pending_terminal_input() -> std::io::Result<()> {
    let console = crossterm_winapi::Console::from(crossterm_winapi::Handle::input_handle()?);
    // The connection child has been reaped, so it can no longer consume console
    // input. Drain only the records already queued; do not chase new keystrokes.
    let pending = console.number_of_console_input_events()?;
    if pending > 16_384 {
        return Err(std::io::Error::other(
            "too many pending console input events",
        ));
    }
    for _ in 0..pending {
        console.read_single_input_event()?;
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn discard_pending_terminal_input() -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "terminal input reset is unavailable on this platform",
    ))
}

fn finish_terminal_connection(
    status: std::io::Result<std::process::ExitStatus>,
    interactive: bool,
    input: &mut impl std::io::BufRead,
    output: &mut impl std::io::Write,
    discard_input: impl FnOnce() -> std::io::Result<()>,
    hold_after_reset_failure: impl FnOnce(std::time::Duration),
) -> Result<std::process::ExitCode, String> {
    let message = match status {
        Ok(status) if status.success() => return Ok(std::process::ExitCode::SUCCESS),
        // Closing the terminal or interrupting the command must not hold it.
        Ok(status) if terminal_was_interrupted(&status) => {
            return Ok(std::process::ExitCode::FAILURE);
        }
        Ok(status) => format!("Connection ended with {status}."),
        Err(error) => format!("Could not start the connection: {error}"),
    };
    writeln!(output, "\n{message}").map_err(|error| error.to_string())?;
    if interactive {
        // Input typed during connection setup must not acknowledge its failure.
        // Reset before printing the prompt, so a deliberate new Enter survives.
        if let Err(error) = discard_input() {
            writeln!(output, "Could not wait for confirmation: {error}")
                .map_err(|error| error.to_string())?;
            writeln!(
                output,
                "This connection attempt will finish in {} seconds. You can also close the terminal now.",
                INPUT_RESET_FAILURE_HOLD.as_secs(),
            )
            .map_err(|error| error.to_string())?;
            output.flush().map_err(|error| error.to_string())?;
            hold_after_reset_failure(INPUT_RESET_FAILURE_HOLD);
            return Ok(std::process::ExitCode::FAILURE);
        }
        writeln!(output, "Press Enter to finish.").map_err(|error| error.to_string())?;
        output.flush().map_err(|error| error.to_string())?;
        let mut acknowledgement = String::new();
        input
            .read_line(&mut acknowledgement)
            .map_err(|error| error.to_string())?;
    }
    Ok(std::process::ExitCode::FAILURE)
}

async fn run_async(command: CliCommand) -> Result<(), String> {
    match command {
        CliCommand::Hosts { json } => {
            let hosts = SshEngine::open_default()
                .map_err(|error| error.to_string())?
                .discover()
                .await
                .map_err(|error| error.to_string())?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&hosts).map_err(|error| error.to_string())?
                );
            } else if hosts.is_empty() {
                println!("No remote shells are currently available.");
            } else {
                for host in hosts {
                    println!("{}\t{}\t{}", host.service_id, host.name, host.device_name);
                }
            }
        }
        CliCommand::Services { json } => {
            let engine = SshEngine::open_default().map_err(|error| error.to_string())?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(engine.services())
                        .map_err(|error| error.to_string())?
                );
            } else if engine.services().is_empty() {
                println!("This device is not exposing any system shells.");
            } else {
                for service in engine.services() {
                    println!("{}\t{}\tmanaged shell", service.id, service.name,);
                }
            }
        }
        CliCommand::Owner => {
            let engine = SshEngine::open_default().map_err(|error| error.to_string())?;
            let owner = engine
                .current_owner()
                .await
                .map_err(|error| error.to_string())?;
            println!(
                "Account ID: {}\nDevice ID: {}",
                owner.account_id, owner.device_id
            );
        }
        CliCommand::ConfirmOwner {
            service_id,
            account_id,
            device_id,
        } => {
            let mut engine = SshEngine::open_default().map_err(|error| error.to_string())?;
            let expected = engine
                .services()
                .iter()
                .find(|service| service.id == service_id)
                .cloned()
                .ok_or_else(|| format!("Unknown service {service_id}"))?;
            let owner = ServiceOwner {
                account_id,
                device_id,
            };
            engine
                .confirm_service_owner(&expected, &owner)
                .await
                .map_err(|error| error.to_string())?;
            println!(
                "Confirmed service {} for account {} on device {}. Saved settings and enabled state are unchanged.",
                expected.id, owner.account_id, owner.device_id
            );
        }
        CliCommand::Expose { name, groups } => {
            let engine = SshEngine::open_default().map_err(|error| error.to_string())?;
            serve(engine, Some((name.unwrap_or_default(), groups))).await?;
        }
        CliCommand::Remove { service_id } => {
            SshEngine::open_default()
                .map_err(|error| error.to_string())?
                .remove_service(&service_id)
                .await
                .map_err(|error| error.to_string())?;
            println!("Removed {service_id}");
        }
        CliCommand::Serve => {
            let engine = SshEngine::open_default().map_err(|error| error.to_string())?;
            serve(engine, None).await?;
        }
        CliCommand::Connect {
            host,
            account_id,
            device_id,
            local_account_id,
            local_device_id,
            provider_endpoint,
            hold_on_error: _,
        } => {
            connect(
                &host,
                account_id.as_deref(),
                device_id.as_deref(),
                local_account_id.as_deref(),
                local_device_id.as_deref(),
                provider_endpoint.as_deref(),
            )
            .await?
        }
    }
    Ok(())
}

// A normal command may remain silent or drain output indefinitely. This bound
// starts only when explicitly releasing an owned forward, matching Provider cleanup.
const FORWARD_CLEANUP_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);
const HOST_RECONCILE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(8);
const HOST_RECONCILE_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);

async fn serve(
    mut engine: SshEngine,
    new_service: Option<(String, Vec<String>)>,
) -> Result<(), String> {
    let mut signals = TerminalSignals::new()?;
    let operation = async {
        let endpoint = crate::shell::ensure_server().await?;
        engine.set_controlled_host(endpoint.clone());
        let owner = engine
            .current_owner()
            .await
            .map_err(|error| error.to_string())?;
        if let Some((name, groups)) = new_service {
            let service = engine
                .add_or_update_service_owned(
                    &SshEngine::new_service_id(),
                    name,
                    "127.0.0.1",
                    endpoint.port,
                    groups,
                    owner.clone(),
                )
                .await
                .map_err(|error| error.to_string())?;
            println!(
                "Saved {} ({}) for account {} on device {}",
                service.name, service.id, owner.account_id, owner.device_id
            );
        }
        let report = engine
            .publish_all()
            .await
            .map_err(|error| error.to_string())?;
        for skipped in report.skipped {
            eprintln!("{skipped}");
        }
        println!(
            "CenteralSSH is running. Eligible saved shells are published; press Ctrl-C to stop."
        );
        // A listener failure must reach the same owned cleanup as Ctrl-C.
        wait_hosting(&engine, &owner, &endpoint).await
    };
    let result = tokio::select! {
        result = operation => result,
        result = signals.recv() => result,
    };
    // Local containment is settled even if the pinned Provider is unavailable.
    let local = crate::shell::shutdown_server().await;
    let remote = SshEngine::stop_runtime_publications()
        .await
        .map_err(|error| error.to_string());
    combine_results(
        combine_results(result, local, "local host cleanup"),
        remote,
        "publication cleanup",
    )
}

async fn wait_hosting(
    engine: &SshEngine,
    owner: &ServiceOwner,
    endpoint: &centeral_sdk::host_control::HostEndpoint,
) -> Result<(), String> {
    let host = crate::shell::wait_server(endpoint);
    tokio::pin!(host);
    let mut interval = tokio::time::interval_at(
        tokio::time::Instant::now() + HOST_RECONCILE_INTERVAL,
        HOST_RECONCILE_INTERVAL,
    );
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_notice: Option<String> = None;
    loop {
        tokio::select! {
            biased;
            result = &mut host => return result,
            _ = interval.tick() => {}
        }
        // No background task survives cancellation: signals or host completion
        // drop this attempt before serve starts its existing owned cleanup.
        let result = tokio::select! {
            biased;
            result = &mut host => return result,
            result = tokio::time::timeout(
                HOST_RECONCILE_BUDGET,
                engine.restore_owned_runtime_publications(owner),
            ) => result,
        };
        let notice = match result {
            Ok(Ok(report)) if report.skipped.is_empty() => None,
            Ok(Ok(report)) => Some(report.skipped.join("; ")),
            Ok(Err(error)) => Some(error.to_string()),
            Err(_) => Some("publication reconciliation timed out".into()),
        };
        if notice != last_notice {
            if let Some(message) = &notice {
                eprintln!("Shell publication recovery: {message}; retrying.");
            } else if last_notice.is_some() {
                eprintln!("Shell publication checks resumed.");
            }
            last_notice = notice;
        }
    }
}

async fn admit_with_local_owner<T>(
    expected: Option<&ServiceOwner>,
    current: impl std::future::Future<Output = Result<ServiceOwner, String>>,
    admit: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    if let Some(expected) = expected
        && current.await? != *expected
    {
        return Err("The Centeral account or device changed. Refresh remote shells, then open the terminal again.".into());
    }
    admit.await
}

async fn connect(
    selector: &str,
    account_id: Option<&str>,
    device_id: Option<&str>,
    local_account_id: Option<&str>,
    local_device_id: Option<&str>,
    provider_endpoint: Option<&std::path::Path>,
) -> Result<(), String> {
    let expected_owner = match (local_account_id, local_device_id) {
        (None, None) => None,
        (Some(account_id), Some(device_id)) => Some(ServiceOwner {
            account_id: account_id.to_owned(),
            device_id: device_id.to_owned(),
        }),
        _ => {
            return Err(
                "Both local account and device are required for a terminal owner constraint".into(),
            );
        }
    };
    let mut signals = TerminalSignals::new()?;
    let mut engine = SshEngine::open_default().map_err(|error| error.to_string())?;
    if let Some(endpoint) = provider_endpoint {
        engine = engine.with_provider_endpoint(endpoint.to_path_buf());
    }
    // Reuse this engine's pinned client for the owner check, discovery and forward.
    let admission = admit_with_local_owner(
        expected_owner.as_ref(),
        async {
            engine
                .current_owner()
                .await
                .map_err(|error| error.to_string())
        },
        async {
            let hosts = engine.discover().await.map_err(|error| error.to_string())?;
            let host = select_host(&hosts, selector, account_id, device_id)?;
            engine
                .connect_with_local_echo(host, local_terminal_echo_enabled())
                .await
                .map_err(|error| error.to_string())
        },
    );
    let forward = tokio::select! {
        result = admission => result?,
        result = signals.recv() => return result,
    };
    let socket = tokio::select! {
        result = tokio::net::TcpStream::connect((forward.record().host.as_str(), forward.record().port)) => {
            result.map_err(|error| format!("could not connect to the Centeral forward: {error}"))
        },
        result = signals.recv() => {
            let close = close_forward_with_deadline(&forward, tokio::time::Instant::now() + FORWARD_CLEANUP_BUDGET).await;
            return combine_results(result, close, "remote terminal cleanup");
        },
    };
    let mut relay = match socket.and_then(|socket| {
        let socket = socket.into_std().map_err(|error| error.to_string())?;
        socket
            .set_nonblocking(false)
            .map_err(|error| error.to_string())?;
        socket
            .set_nodelay(true)
            .map_err(|error| error.to_string())?;
        start_stdio_relay(socket)
    }) {
        Ok(relay) => relay,
        Err(error) => {
            let close = close_forward_with_deadline(
                &forward,
                tokio::time::Instant::now() + FORWARD_CLEANUP_BUDGET,
            )
            .await;
            return combine_results(Err(error), close, "remote terminal cleanup");
        }
    };
    let (result, cancelled) = tokio::select! {
        result = relay.completed() => (result, false),
        result = signals.recv() => (result, true),
    };
    let deadline = tokio::time::Instant::now() + FORWARD_CLEANUP_BUDGET;
    if cancelled {
        relay.interrupt();
    }
    let close = close_forward_with_deadline(&forward, deadline).await;
    let output = if cancelled {
        // Reuse the remaining explicit-close budget; do not add a drain timeout
        // to ordinary stdin EOF or a new allowance after remote cleanup.
        match tokio::time::timeout_at(deadline, relay.completed()).await {
            Ok(result) => result,
            Err(_) => Err("Terminal output remains blocked in a process-scoped thread; it was not joined before the cleanup deadline".into()),
        }
    } else {
        Ok(())
    };
    combine_results(
        combine_results(result, output, "local output completion"),
        close,
        "remote terminal cleanup",
    )
}

async fn close_forward_with_deadline(
    forward: &centeral_sdk::OwnedLocalForward,
    deadline: tokio::time::Instant,
) -> Result<(), String> {
    match tokio::time::timeout_at(deadline, forward.close()).await {
        Ok(result) => result.map_err(|error| error.to_string()),
        Err(_) => {
            Err("Connection closed locally; remote terminal cleanup is not yet confirmed".into())
        }
    }
}

fn combine_results(
    first: Result<(), String>,
    second: Result<(), String>,
    label: &str,
) -> Result<(), String> {
    match (first, second) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(error)) => Err(format!("{label}: {error}")),
        (Err(error), Err(other)) => Err(format!("{error}; {label}: {other}")),
    }
}

// These are ordinary process-owned threads, not Tokio blocking tasks: a console
// reader or redirected stdout can remain blocked until process exit. The lease
// owns remote lifetime independently; only completed output is reported joined.
struct StdioRelay {
    socket: std::net::TcpStream,
    completion: tokio::sync::oneshot::Receiver<Result<(), String>>,
    output: Option<std::thread::JoinHandle<()>>,
}

impl StdioRelay {
    fn interrupt(&self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }

    async fn completed(&mut self) -> Result<(), String> {
        let result = (&mut self.completion)
            .await
            .map_err(|_| "Terminal output worker ended without a completion result".to_string())?;
        if let Some(worker) = self.output.take() {
            worker
                .join()
                .map_err(|_| "Terminal output worker panicked".to_string())?;
        }
        result
    }
}

impl Drop for StdioRelay {
    fn drop(&mut self) {
        self.interrupt();
    }
}

fn local_terminal_echo_enabled() -> bool {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return false;
    }
    #[cfg(unix)]
    {
        use rustix::termios::{LocalModes, tcgetattr};
        tcgetattr(std::io::stdin()).is_ok_and(|mode| {
            mode.local_modes
                .contains(LocalModes::ICANON | LocalModes::ECHO)
        })
    }
    #[cfg(windows)]
    {
        const ENABLE_LINE_INPUT: u32 = 0x0002;
        const ENABLE_ECHO_INPUT: u32 = 0x0004;
        crossterm_winapi::Handle::input_handle()
            .and_then(|handle| crossterm_winapi::ConsoleMode::from(handle).mode())
            .is_ok_and(|mode| {
                mode & (ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT)
                    == ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT
            })
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

fn start_stdio_relay(socket: std::net::TcpStream) -> Result<StdioRelay, String> {
    #[cfg(windows)]
    let console_crlf = {
        use std::io::IsTerminal;
        const ENABLE_LINE_INPUT: u32 = 0x0002;
        std::io::stdin().is_terminal()
            && crossterm_winapi::Handle::input_handle()
                .and_then(|handle| crossterm_winapi::ConsoleMode::from(handle).mode())
                .is_ok_and(|mode| mode & ENABLE_LINE_INPUT != 0)
    };
    #[cfg(not(windows))]
    let console_crlf = false;
    start_relay(socket, std::io::stdin(), std::io::stdout(), console_crlf)
}

fn start_relay(
    socket: std::net::TcpStream,
    mut input: impl std::io::Read + Send + 'static,
    mut output: impl std::io::Write + Send + 'static,
    console_crlf: bool,
) -> Result<StdioRelay, String> {
    let mut input_socket = socket.try_clone().map_err(|error| error.to_string())?;
    let mut output_socket = socket.try_clone().map_err(|error| error.to_string())?;
    let (input_sender, input_receiver) = std::sync::mpsc::channel();
    let (sender, completion) = tokio::sync::oneshot::channel();
    let worker = std::thread::Builder::new()
        .name("centeralssh-output".into())
        .spawn(move || {
            let result = (|| {
                copy_terminal_output(&mut output_socket, &mut output)
                    .map_err(|error| error.to_string())?;
                if let Ok(result) = input_receiver.try_recv() {
                    result?;
                }
                Ok(())
            })();
            let _ = sender.send(result);
        })
        .map_err(|error| error.to_string())?;
    if let Err(error) = std::thread::Builder::new()
        .name("centeralssh-input".into())
        .spawn(move || {
            let completed = |result| {
                let _ = input_sender.send(result);
            };
            let _ = if console_crlf {
                pump_console_input(&mut input_socket, &mut input, completed)
            } else {
                pump_input(&mut input_socket, &mut input, completed)
            };
        })
    {
        let _ = socket.shutdown(std::net::Shutdown::Both);
        return Err(format!("could not start terminal input worker: {error}"));
    }
    Ok(StdioRelay {
        socket,
        completion,
        output: Some(worker),
    })
}

// Deliver each received chunk before waiting for more remote output. Stdout
// buffers incomplete lines, including prompts that wait for the user's next input.
fn copy_terminal_output(
    input: &mut impl std::io::Read,
    output: &mut impl std::io::Write,
) -> std::io::Result<()> {
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let count = match input.read(&mut buffer) {
            Ok(0) => return output.flush(),
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        output.write_all(&buffer[..count])?;
        output.flush()?;
    }
}

#[cfg(unix)]
struct TerminalSignals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl TerminalSignals {
    fn new() -> Result<Self, String> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt()).map_err(|error| error.to_string())?,
            terminate: signal(SignalKind::terminate()).map_err(|error| error.to_string())?,
            hangup: signal(SignalKind::hangup()).map_err(|error| error.to_string())?,
        })
    }

    async fn recv(&mut self) -> Result<(), String> {
        tokio::select! {
            _ = self.interrupt.recv() => {},
            _ = self.terminate.recv() => {},
            _ = self.hangup.recv() => {},
        }
        Ok(())
    }
}

#[cfg(windows)]
struct TerminalSignals {
    interrupt: tokio::signal::windows::CtrlC,
    terminate: tokio::signal::windows::CtrlBreak,
    close: tokio::signal::windows::CtrlClose,
    logoff: tokio::signal::windows::CtrlLogoff,
    shutdown: tokio::signal::windows::CtrlShutdown,
}

#[cfg(windows)]
impl TerminalSignals {
    fn new() -> Result<Self, String> {
        use tokio::signal::windows::*;
        Ok(Self {
            interrupt: ctrl_c().map_err(|error| error.to_string())?,
            terminate: ctrl_break().map_err(|error| error.to_string())?,
            close: ctrl_close().map_err(|error| error.to_string())?,
            logoff: ctrl_logoff().map_err(|error| error.to_string())?,
            shutdown: ctrl_shutdown().map_err(|error| error.to_string())?,
        })
    }

    async fn recv(&mut self) -> Result<(), String> {
        tokio::select! {
            _ = self.interrupt.recv() => {},
            _ = self.terminate.recv() => {},
            _ = self.close.recv() => {},
            _ = self.logoff.recv() => {},
            _ = self.shutdown.recv() => {},
        }
        Ok(())
    }
}

#[cfg(not(any(unix, windows)))]
struct TerminalSignals;

#[cfg(not(any(unix, windows)))]
impl TerminalSignals {
    fn new() -> Result<Self, String> {
        Ok(Self)
    }
    async fn recv(&mut self) -> Result<(), String> {
        tokio::signal::ctrl_c()
            .await
            .map_err(|error| error.to_string())
    }
}

fn pump_input(
    socket: &mut std::net::TcpStream,
    input: &mut impl std::io::Read,
    completed: impl FnOnce(Result<(), String>),
) -> std::io::Result<()> {
    let copied = std::io::copy(input, &mut *socket).map(|_| ());
    finish_input(copied, completed, || {
        socket.shutdown(std::net::Shutdown::Write)
    })
}

// Windows cooked console Enter produces CRLF, while a remote piped shell expects LF.
// Keep this separate from the raw pump: redirected bytes and other platforms are literal.
fn pump_console_input(
    socket: &mut std::net::TcpStream,
    input: &mut impl std::io::Read,
    completed: impl FnOnce(Result<(), String>),
) -> std::io::Result<()> {
    let copied = copy_console_input(input, socket);
    finish_input(copied, completed, || {
        socket.shutdown(std::net::Shutdown::Write)
    })
}

fn finish_input(
    copied: std::io::Result<()>,
    completed: impl FnOnce(Result<(), String>),
    shutdown: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    match copied {
        Err(error) => {
            // Publish the decided failure before our FIN can make the peer close
            // its output. The output worker must not wait for blocked stdin.
            completed(Err(error.to_string()));
            let _ = shutdown();
            Err(error)
        }
        Ok(()) => {
            let result = shutdown();
            completed(result.as_ref().map(|_| ()).map_err(ToString::to_string));
            result
        }
    }
}

fn copy_console_input(
    input: &mut impl std::io::Read,
    output: &mut impl std::io::Write,
) -> std::io::Result<()> {
    let mut buffer = [0_u8; 16 * 1024];
    // One held CR from the previous read may precede this entire batch.
    let mut converted = [0_u8; 16 * 1024 + 1];
    let mut pending_cr = false;
    loop {
        let count = match input.read(&mut buffer) {
            Ok(0) => {
                if pending_cr {
                    output.write_all(b"\r")?;
                }
                return Ok(());
            }
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                // The raw pump would already have delivered this consumed CR.
                if pending_cr {
                    output.write_all(b"\r")?;
                }
                return Err(error);
            }
        };
        let mut length = 0;
        for &byte in &buffer[..count] {
            if pending_cr && byte != b'\n' {
                converted[length] = b'\r';
                length += 1;
            }
            pending_cr = byte == b'\r';
            if !pending_cr {
                converted[length] = byte;
                length += 1;
            }
        }
        // Batch each read, including partial lines; never send one TCP write per byte.
        output.write_all(&converted[..length])?;
    }
}

fn select_host<'a>(
    hosts: &'a [HostRecord],
    selector: &str,
    account_id: Option<&str>,
    device_id: Option<&str>,
) -> Result<&'a HostRecord, String> {
    match (account_id, device_id) {
        (Some(account), Some(device)) => {
            return hosts
                .iter()
                .find(|host| {
                    host.service_id == selector
                        && host.account_id == account
                        && host.device_id == device
                })
                .ok_or_else(|| {
                    "no available host matches that account, device and service ID".into()
                });
        }
        (None, None) => {}
        _ => return Err("--account-id and --device-id must be supplied together".into()),
    }
    let by_service = hosts
        .iter()
        .filter(|host| host.service_id == selector)
        .collect::<Vec<_>>();
    match by_service.as_slice() {
        [host] => return Ok(host),
        [] => {}
        _ => {
            return Err(format!(
                "more than one host uses service ID {selector:?}; specify --account-id and --device-id (shown by hosts --json)"
            ));
        }
    }
    let matches = hosts
        .iter()
        .filter(|host| host.name.eq_ignore_ascii_case(selector))
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [host] => Ok(host),
        [] => Err(format!("no available host matches {selector:?}")),
        _ => Err(format!(
            "more than one host is named {selector:?}; use its service ID"
        )),
    }
}

#[cfg(test)]
mod tests {

    struct RelayOutput(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for RelayOutput {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn terminal_prompt_is_visible_before_reading_more_output() {
        struct PromptReader {
            phase: u8,
            visible: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        }
        impl std::io::Read for PromptReader {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                match self.phase {
                    0 => {
                        self.phase = 1;
                        Err(std::io::ErrorKind::Interrupted.into())
                    }
                    1 => {
                        self.phase = 2;
                        bytes[..6].copy_from_slice(b"Name: ");
                        Ok(6)
                    }
                    _ => {
                        // Inspect the underlying sink before EOF or another read can
                        // release the buffered prompt. Do not hold its lock on panic.
                        let visible = self.visible.lock().unwrap().clone();
                        assert_eq!(visible.as_slice(), b"Name: ");
                        Ok(0)
                    }
                }
            }
        }

        let visible = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut input = PromptReader {
            phase: 0,
            visible: visible.clone(),
        };
        let mut output = std::io::BufWriter::with_capacity(64, RelayOutput(visible.clone()));
        super::copy_terminal_output(&mut input, &mut output).unwrap();
        assert_eq!(visible.lock().unwrap().as_slice(), b"Name: ");
    }

    #[test]
    fn terminal_flush_failure_is_reported_before_reading_more_output() {
        struct OneChunk(bool);
        impl std::io::Read for OneChunk {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                assert!(!self.0, "a failed output flush must stop further reads");
                self.0 = true;
                bytes[..6].copy_from_slice(b"Name: ");
                Ok(6)
            }
        }
        struct FlushFailure;
        impl std::io::Write for FlushFailure {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
        }

        let error =
            super::copy_terminal_output(&mut OneChunk(false), &mut FlushFailure).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }

    // All fixture writers are finite or have a later-declared release guard.
    // On an assertion panic, release runs first, then this guard shuts the socket
    // and joins output before the failed test is allowed to unwind further.
    struct RelayTestCleanup(StdioRelay);

    impl std::ops::Deref for RelayTestCleanup {
        type Target = StdioRelay;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl std::ops::DerefMut for RelayTestCleanup {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.0
        }
    }

    impl Drop for RelayTestCleanup {
        fn drop(&mut self) {
            self.0.interrupt();
            if let Some(worker) = self.0.output.take() {
                let _ = worker.join();
            }
        }
    }

    fn relay_test_pair(
        input: impl std::io::Read + Send + 'static,
        output: impl std::io::Write + Send + 'static,
    ) -> (RelayTestCleanup, std::net::TcpStream) {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        peer.set_write_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        (
            RelayTestCleanup(start_relay(client, input, output, false).unwrap()),
            peer,
        )
    }

    #[test]
    fn input_failure_is_reported_before_half_close_and_preserves_error_precedence() {
        use std::io::{Error, ErrorKind};
        use std::sync::mpsc::{TryRecvError, channel};

        for copy_failure in [
            None,
            Some(ErrorKind::ConnectionReset),
            Some(ErrorKind::BrokenPipe),
        ] {
            for shutdown_fails in [false, true] {
                let (sender, receiver) = channel();
                let copy_message = copy_failure.map(|kind| format!("input {kind:?}"));
                let copied = match copy_failure {
                    Some(kind) => Err(Error::new(kind, copy_message.clone().unwrap())),
                    None => Ok(()),
                };
                let mut shutdown_called = false;
                let result = finish_input(
                    copied,
                    |result| sender.send(result).unwrap(),
                    || {
                        shutdown_called = true;
                        // Model a peer that closes its output immediately on our FIN.
                        // Its nonblocking completion check must already see a copy error.
                        if let Some(message) = &copy_message {
                            assert_eq!(receiver.try_recv().unwrap(), Err(message.clone()));
                        } else {
                            assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
                        }
                        if shutdown_fails {
                            Err(Error::new(ErrorKind::NotConnected, "half-close failed"))
                        } else {
                            Ok(())
                        }
                    },
                );
                assert!(shutdown_called);
                match copy_failure {
                    Some(kind) => {
                        let error = result.unwrap_err();
                        assert_eq!(error.kind(), kind);
                        assert_eq!(error.to_string(), copy_message.unwrap());
                    }
                    None if shutdown_fails => {
                        let error = result.unwrap_err();
                        assert_eq!(error.kind(), ErrorKind::NotConnected);
                        assert_eq!(error.to_string(), "half-close failed");
                        assert_eq!(
                            receiver.try_recv().unwrap(),
                            Err("half-close failed".into())
                        );
                    }
                    None => {
                        result.unwrap();
                        assert_eq!(receiver.try_recv().unwrap(), Ok(()));
                    }
                }
                assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
            }
        }
    }

    #[tokio::test]
    async fn terminal_input_failure_keeps_output_tail_and_reports_error_for_both_pumps() {
        use std::io::{Read, Write};
        for console in [false, true] {
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            peer.set_write_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let output = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let input = ConsoleChunks {
                chunks: [b"printf retained\r".to_vec(), b"\n".to_vec()].into(),
                interrupt_once: false,
                final_error: Some(std::io::ErrorKind::ConnectionReset),
                reads: 0,
            };
            let mut relay = RelayTestCleanup(
                start_relay(client, input, RelayOutput(output.clone()), console).unwrap(),
            );
            let mut accepted = Vec::new();
            peer.read_to_end(&mut accepted).unwrap();
            let expected: &[u8] = if console {
                b"printf retained\n"
            } else {
                b"printf retained\r\n"
            };
            assert_eq!(accepted, expected);
            assert!(matches!(
                relay.completion.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));
            peer.write_all(b"retained output after input failure\n")
                .unwrap();
            peer.shutdown(std::net::Shutdown::Write).unwrap();
            let error = tokio::time::timeout(std::time::Duration::from_secs(2), relay.completed())
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(
                error,
                std::io::Error::from(std::io::ErrorKind::ConnectionReset).to_string()
            );
            assert!(
                relay.output.is_none(),
                "completed output worker must be joined"
            );
            assert_eq!(
                *output.lock().unwrap(),
                b"retained output after input failure\n"
            );
        }
    }

    #[tokio::test]
    async fn terminal_stdin_eof_keeps_delayed_output_until_peer_fin() {
        use std::io::{Read, Write};
        let output = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (mut relay, mut peer) = relay_test_pair(
            std::io::Cursor::new(b"printf delayed\n".to_vec()),
            RelayOutput(output.clone()),
        );
        let mut command = Vec::new();
        peer.read_to_end(&mut command).unwrap();
        assert_eq!(command, b"printf delayed\n");
        assert!(matches!(
            relay.completion.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        peer.write_all(b"delayed output\n").unwrap();
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), relay.completed())
            .await
            .unwrap()
            .unwrap();
        assert!(
            relay.output.is_none(),
            "completed output worker must be joined"
        );
        assert_eq!(*output.lock().unwrap(), b"delayed output\n");
    }

    #[tokio::test]
    async fn terminal_explicit_cancel_joins_silent_socket_output() {
        use std::io::Read;
        let (mut relay, mut peer) = relay_test_pair(std::io::empty(), std::io::sink());
        let mut command = Vec::new();
        peer.read_to_end(&mut command).unwrap();
        assert!(matches!(
            relay.completion.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        relay.interrupt();
        tokio::time::timeout(std::time::Duration::from_secs(2), relay.completed())
            .await
            .unwrap()
            .unwrap();
        assert!(relay.output.is_none());
        // The peer deliberately remains open and silent: completion came from
        // explicit local shutdown, not a fabricated remote FIN or idle timer.
        drop(peer);
    }

    struct ReleaseOutputOnDrop(Option<std::sync::mpsc::Sender<()>>);

    impl Drop for ReleaseOutputOnDrop {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    struct GatedOutput {
        entered: Option<tokio::sync::oneshot::Sender<()>>,
        release: std::sync::mpsc::Receiver<()>,
    }

    impl std::io::Write for GatedOutput {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if let Some(sender) = self.entered.take() {
                let _ = sender.send(());
                self.release
                    .recv()
                    .map_err(|_| std::io::Error::other("output gate closed"))?;
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn terminal_blocked_output_is_not_reported_joined_at_close_deadline() {
        use std::io::Write;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        // Release on every failure/panic path before dropping the relay.
        let (mut relay, mut peer) = relay_test_pair(
            std::io::empty(),
            GatedOutput {
                entered: Some(entered_tx),
                release: release_rx,
            },
        );
        let release = ReleaseOutputOnDrop(Some(release_tx));
        peer.write_all(b"blocked redirected output").unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), entered_rx)
            .await
            .unwrap()
            .unwrap();
        relay.interrupt();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(1);
        assert!(
            tokio::time::timeout_at(deadline, relay.completed())
                .await
                .is_err()
        );
        assert!(
            relay.output.is_some(),
            "deadline expiry must not claim the blocked worker was joined"
        );
        drop(release);
        tokio::time::timeout(std::time::Duration::from_secs(2), relay.completed())
            .await
            .unwrap()
            .unwrap();
        assert!(relay.output.is_none());
    }

    use super::*;
    use std::io::Read;

    fn host(account: &str, device: &str, service: &str, name: &str) -> HostRecord {
        HostRecord {
            terminal_protocol: None,
            account_id: account.into(),
            device_id: device.into(),
            service_id: service.into(),
            name: name.into(),
            device_name: device.into(),
            tunnel_id: service.into(),
            active: true,
            updated_at: 0,
            group_ids: vec![],
        }
    }

    #[test]
    fn connect_parser_preserves_legacy_usage_and_requires_paired_identity() {
        let legacy = Args::try_parse_from(["centeralssh", "connect", "Kitchen"]).unwrap();
        assert!(matches!(legacy.command, Some(CliCommand::Connect {
            host, account_id: None, device_id: None, local_account_id: None,
            local_device_id: None, provider_endpoint: None, hold_on_error: false,
        }) if host == "Kitchen"));
        for flag in ["--account-id", "--device-id"] {
            assert!(
                Args::try_parse_from(["centeralssh", "connect", flag, "one", "service"]).is_err()
            );
        }
        let exact = Args::try_parse_from([
            "centeralssh",
            "connect",
            "--account-id",
            "-account '$()",
            "--device-id",
            "--device ; quoted",
            "--",
            "-service; literal",
        ])
        .unwrap();
        assert!(matches!(exact.command, Some(CliCommand::Connect {
            host, account_id: Some(account), device_id: Some(device), local_account_id: None,
            local_device_id: None, provider_endpoint: None, hold_on_error: false,
        }) if host == "-service; literal" && account == "-account '$()" && device == "--device ; quoted"));
    }

    #[test]
    fn connect_parser_keeps_a_literal_explicit_provider_endpoint() {
        let endpoint = "/Users/A's $HOME/endpoint\nfile.json";
        let args = Args::try_parse_from([
            "centeralssh",
            "connect",
            "--account-id",
            "account",
            "--device-id",
            "device",
            "--provider-endpoint",
            endpoint,
            "--",
            "-opaque-service",
        ])
        .unwrap();
        assert!(matches!(args.command, Some(CliCommand::Connect {
            host, account_id: Some(account), device_id: Some(device), local_account_id: None,
            local_device_id: None, provider_endpoint: Some(path), hold_on_error: false,
        }) if host == "-opaque-service" && account == "account" && device == "device"
            && path == std::path::Path::new(endpoint)));
    }

    #[test]
    fn local_owner_options_are_paired_and_preserve_explicit_cli_usage() {
        for flag in ["--local-account-id", "--local-device-id"] {
            assert!(
                Args::try_parse_from(["centeralssh", "connect", flag, "owner", "service"]).is_err()
            );
        }
        let args = Args::try_parse_from([
            "centeralssh",
            "connect",
            "--local-account-id",
            "-local-account",
            "--local-device-id",
            "local-device",
            "--",
            "service",
        ])
        .unwrap();
        assert!(matches!(args.command, Some(CliCommand::Connect {
            host, account_id: None, device_id: None,
            local_account_id: Some(account), local_device_id: Some(device),
            provider_endpoint: None, hold_on_error: false,
        }) if host == "service" && account == "-local-account" && device == "local-device"));
        let command = terminal_connection_command(
            std::path::Path::new("centeralssh"),
            "service",
            None,
            None,
            None,
            None,
            None,
        );
        let args =
            Args::try_parse_from(std::iter::once(command.get_program()).chain(command.get_args()))
                .unwrap();
        assert!(matches!(
            args.command,
            Some(CliCommand::Connect {
                local_account_id: None,
                local_device_id: None,
                hold_on_error: false,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn connection_owner_check_precedes_discovery_and_forward_admission() {
        use std::cell::RefCell;
        let expected = ServiceOwner {
            account_id: "local-a".into(),
            device_id: "device-a".into(),
        };
        let hosts = vec![host(
            "remote-account",
            "remote-device",
            "service",
            "Shared shell",
        )];
        for (expected_owner, current, admitted, checked) in [
            (Some(&expected), Ok(expected.clone()), true, true),
            (
                Some(&expected),
                Ok(ServiceOwner {
                    account_id: "local-b".into(),
                    ..expected.clone()
                }),
                false,
                true,
            ),
            (
                Some(&expected),
                Ok(ServiceOwner {
                    device_id: "device-b".into(),
                    ..expected.clone()
                }),
                false,
                true,
            ),
            (
                Some(&expected),
                Err("Provider unavailable".to_owned()),
                false,
                true,
            ),
            (
                None,
                Err("must not be read for explicit CLI use".to_owned()),
                true,
                false,
            ),
        ] {
            let events = RefCell::new(Vec::new());
            let result = admit_with_local_owner(
                expected_owner,
                async {
                    events.borrow_mut().push("owner");
                    current
                },
                async {
                    events.borrow_mut().push("discover");
                    let selected = select_host(
                        &hosts,
                        "service",
                        Some("remote-account"),
                        Some("remote-device"),
                    )?;
                    assert_eq!(selected, &hosts[0], "remote selection is unchanged");
                    events.borrow_mut().push("forward");
                    Ok::<_, String>(())
                },
            )
            .await;
            assert_eq!(result.is_ok(), admitted);
            assert_eq!(
                events.into_inner(),
                match (admitted, checked) {
                    (true, true) => vec!["owner", "discover", "forward"],
                    (true, false) => vec!["discover", "forward"],
                    (false, true) => vec!["owner"],
                    _ => unreachable!(),
                }
            );
            if let Err(error) = result {
                assert!(
                    !error.contains("local-a")
                        && !error.contains("local-b")
                        && !error.contains("device-a")
                        && !error.contains("device-b")
                );
            }
        }
    }

    #[test]
    fn unique_legacy_selectors_work_and_service_collisions_require_exact_identity() {
        let mut hosts = vec![host("account", "device", "service", "Kitchen")];
        for selector in ["service", "kItChEn"] {
            assert_eq!(
                select_host(&hosts, selector, None, None).unwrap().device_id,
                "device"
            );
        }
        hosts.push(host("account", "other-device", "service", "Office"));
        assert!(
            select_host(&hosts, "service", None, None)
                .unwrap_err()
                .contains("--account-id")
        );
        assert_eq!(
            select_host(&hosts, "Office", None, None).unwrap().device_id,
            "other-device"
        );
        hosts.push(host("other-account", "device", "other-service", "Kitchen"));
        assert!(select_host(&hosts, "Kitchen", None, None).is_err());
    }

    #[test]
    fn exact_selector_survives_reordering_and_rejects_removed_or_name_only_matches() {
        let target = host("account", "device", "service", "Kitchen");
        let mut hosts = vec![
            host("other-account", "device", "service", "Kitchen"),
            host("account", "other-device", "service", "Kitchen"),
            target,
        ];
        for _ in 0..hosts.len() {
            let selected = select_host(&hosts, "service", Some("account"), Some("device")).unwrap();
            assert_eq!(selected.account_id, "account");
            assert_eq!(selected.device_id, "device");
            assert_eq!(selected.service_id, "service");
            hosts.rotate_left(1);
        }
        hosts.retain(|host| host.account_id != "account" || host.device_id != "device");
        hosts.push(host("account", "device", "different-service", "service"));
        assert!(select_host(&hosts, "service", Some("account"), Some("device")).is_err());
        assert!(select_host(&hosts, "service", Some("account"), None).is_err());
    }

    #[test]
    fn gui_connection_child_preserves_identity_endpoint_and_does_not_recurse() {
        let endpoint = std::path::Path::new("endpoint '$HOME; literal.json");
        let command = terminal_connection_command(
            std::path::Path::new("app with spaces"),
            "-service; literal",
            Some("-account '$()"),
            Some("device ; literal"),
            Some("local account '$()"),
            Some("local device ; literal"),
            Some(endpoint),
        );
        assert_eq!(command.get_envs().count(), 0);
        let args =
            Args::try_parse_from(std::iter::once(command.get_program()).chain(command.get_args()))
                .unwrap();
        assert!(matches!(args.command, Some(CliCommand::Connect {
            host, account_id: Some(account), device_id: Some(device),
            local_account_id: Some(local_account), local_device_id: Some(local_device),
            provider_endpoint: Some(path), hold_on_error: false,
        }) if host == "-service; literal" && account == "-account '$()"
            && device == "device ; literal" && path == endpoint
            && local_account == "local account '$()" && local_device == "local device ; literal"));
        let gui =
            Args::try_parse_from(["centeralssh", "connect", "--hold-on-error", "--", "service"])
                .unwrap();
        assert!(matches!(
            gui.command,
            Some(CliCommand::Connect {
                hold_on_error: true,
                ..
            })
        ));
    }

    // Runs only as the explicitly selected child of the following tests.
    #[test]
    fn terminal_connection_exit_probe() {
        match std::env::var("CENTERALSSH_TERMINAL_EXIT_PROBE").as_deref() {
            Ok("failure") => {
                eprintln!("centeralssh: remote tunnel was rejected");
                std::process::exit(1);
            }
            Ok("success") => std::process::exit(0),
            _ => {}
        }
    }

    fn connection_exit_probe(mode: &str) -> std::process::Output {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli::tests::terminal_connection_exit_probe",
                "--nocapture",
            ])
            .env("CENTERALSSH_TERMINAL_EXIT_PROBE", mode)
            .output()
            .unwrap()
    }

    struct NoInputRead;

    impl std::io::Read for NoInputRead {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            panic!("this exit must not wait for input")
        }
    }

    impl std::io::BufRead for NoInputRead {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            panic!("this exit must not wait for input")
        }
        fn consume(&mut self, _: usize) {
            panic!("this exit must not wait for input")
        }
    }

    #[test]
    fn failed_gui_connection_keeps_child_error_until_acknowledged() {
        let child = connection_exit_probe("failure");
        assert_eq!(child.status.code(), Some(1));
        let mut input = std::io::Cursor::new(b"\n");
        let mut output = child.stderr;
        assert_eq!(
            finish_terminal_connection(
                Ok(child.status),
                true,
                &mut input,
                &mut output,
                || Ok(()),
                |_| panic!("successful input reset must not delay"),
            )
            .unwrap(),
            std::process::ExitCode::FAILURE,
        );
        assert_eq!(input.position(), 1);
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("centeralssh: remote tunnel was rejected"));
        assert!(text.contains("Press Enter to finish."));
    }

    #[test]
    fn successful_gui_eof_and_noninteractive_errors_never_wait() {
        for (mode, interactive, expected) in [
            ("success", true, std::process::ExitCode::SUCCESS),
            ("failure", false, std::process::ExitCode::FAILURE),
        ] {
            let child = connection_exit_probe(mode);
            let mut output = child.stderr;
            assert_eq!(
                finish_terminal_connection(
                    Ok(child.status),
                    interactive,
                    &mut NoInputRead,
                    &mut output,
                    || panic!("this exit must not reset terminal input"),
                    |_| panic!("this exit must not delay"),
                )
                .unwrap(),
                expected,
            );
            assert!(!String::from_utf8(output).unwrap().contains("Press Enter"));
        }
    }

    #[test]
    fn connection_spawn_error_remains_visible_and_terminal_eof_releases_it() {
        let status = std::process::Command::new("invalid\0executable").status();
        assert!(status.is_err());
        let mut input = std::io::Cursor::new(b"");
        let mut output = Vec::new();
        assert_eq!(
            finish_terminal_connection(
                status,
                true,
                &mut input,
                &mut output,
                || Ok(()),
                |_| panic!("successful input reset must not delay"),
            )
            .unwrap(),
            std::process::ExitCode::FAILURE,
        );
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("Could not start the connection:"));
        assert!(text.contains("Press Enter"));
    }

    #[cfg(unix)]
    #[test]
    fn interrupted_terminal_does_not_hold_but_a_crash_does() {
        use std::os::unix::process::ExitStatusExt;
        for signal in [1, 2, 15] {
            let mut output = Vec::new();
            assert_eq!(
                finish_terminal_connection(
                    Ok(std::process::ExitStatus::from_raw(signal)),
                    true,
                    &mut NoInputRead,
                    &mut output,
                    || panic!("this exit must not reset terminal input"),
                    |_| panic!("this exit must not delay"),
                )
                .unwrap(),
                std::process::ExitCode::FAILURE,
            );
            assert!(output.is_empty());
        }
        let mut input = std::io::Cursor::new(b"\n");
        let mut output = Vec::new();
        assert_eq!(
            finish_terminal_connection(
                Ok(std::process::ExitStatus::from_raw(11)),
                true,
                &mut input,
                &mut output,
                || Ok(()),
                |_| panic!("successful input reset must not delay"),
            )
            .unwrap(),
            std::process::ExitCode::FAILURE,
        );
        assert_eq!(input.position(), 1);
        assert!(String::from_utf8(output).unwrap().contains("Press Enter"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_ctrl_c_does_not_hold_the_console() {
        use std::os::windows::process::ExitStatusExt;
        let mut output = Vec::new();
        assert_eq!(
            finish_terminal_connection(
                Ok(std::process::ExitStatus::from_raw(0xC000_013A)),
                true,
                &mut NoInputRead,
                &mut output,
                || panic!("this exit must not reset terminal input"),
                |_| panic!("this exit must not delay"),
            )
            .unwrap(),
            std::process::ExitCode::FAILURE,
        );
        assert!(output.is_empty());
    }

    #[test]
    fn failed_connection_resets_input_before_showing_acknowledgement() {
        use std::cell::Cell;
        use std::rc::Rc;

        struct PromptOutput {
            bytes: Vec<u8>,
            reset: Rc<Cell<bool>>,
        }
        impl std::io::Write for PromptOutput {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.bytes.extend_from_slice(bytes);
                if self
                    .bytes
                    .windows(b"Press Enter".len())
                    .any(|part| part == b"Press Enter")
                {
                    assert!(self.reset.get(), "the prompt must follow the input reset");
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let child = connection_exit_probe("failure");
        let reset = Rc::new(Cell::new(false));
        let mut output = PromptOutput {
            bytes: child.stderr,
            reset: reset.clone(),
        };
        let mut input = std::io::Cursor::new(b"\n");
        let code = finish_terminal_connection(
            Ok(child.status),
            true,
            &mut input,
            &mut output,
            || {
                assert!(!reset.replace(true));
                Ok(())
            },
            |_| panic!("successful input reset must not delay"),
        )
        .unwrap();
        assert_eq!(code, std::process::ExitCode::FAILURE);
        assert!(reset.get());
        assert_eq!(input.position(), 1);
        assert!(
            String::from_utf8(output.bytes)
                .unwrap()
                .contains("remote tunnel was rejected")
        );
    }

    #[test]
    fn failed_input_reset_keeps_error_without_reading_or_claiming_a_fresh_prompt() {
        let child = connection_exit_probe("failure");
        let mut output = child.stderr;
        let mut held = Vec::new();
        let code = finish_terminal_connection(
            Ok(child.status),
            true,
            &mut NoInputRead,
            &mut output,
            || {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "reset denied",
                ))
            },
            |duration| held.push(duration),
        )
        .unwrap();
        assert_eq!(code, std::process::ExitCode::FAILURE);
        assert_eq!(held, [std::time::Duration::from_secs(5)]);
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("centeralssh: remote tunnel was rejected"));
        assert!(text.contains("Could not wait for confirmation: reset denied"));
        assert!(text.contains("This connection attempt will finish in 5 seconds."));
        assert!(!text.contains("Press Enter"));
    }

    #[cfg(unix)]
    #[test]
    fn input_reset_rejects_a_nonterminal_file() {
        let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        assert!(discard_terminal_input(file).is_err());
    }

    #[test]
    fn piped_input_half_closes_the_socket_after_the_last_byte() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).unwrap();
            bytes
        });
        let mut stream = std::net::TcpStream::connect(address).unwrap();
        pump_input(&mut stream, &mut &b"echo complete\n"[..], |_| {}).unwrap();
        assert_eq!(server.join().unwrap(), b"echo complete\n");
    }

    struct ConsoleChunks {
        chunks: std::collections::VecDeque<Vec<u8>>,
        interrupt_once: bool,
        final_error: Option<std::io::ErrorKind>,
        reads: usize,
    }

    impl std::io::Read for ConsoleChunks {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.reads += 1;
            if std::mem::take(&mut self.interrupt_once) {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            if let Some(chunk) = self.chunks.pop_front() {
                assert!(chunk.len() <= buffer.len());
                buffer[..chunk.len()].copy_from_slice(&chunk);
                return Ok(chunk.len());
            }
            match self.final_error.take() {
                Some(kind) => Err(kind.into()),
                None => Ok(0),
            }
        }
    }

    #[test]
    fn console_input_normalizes_only_crlf_and_half_closes_after_the_last_byte() {
        let chunks: [&[u8]; 5] = [b"pwd\r", b"\ncaf\xc3", b"\xa9\0\rX\r", b"\r\nend", b"\r"];
        for console in [false, true] {
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let address = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                    .unwrap();
                let mut bytes = Vec::new();
                stream.read_to_end(&mut bytes).unwrap();
                bytes
            });
            let mut input = ConsoleChunks {
                chunks: chunks.iter().map(|chunk| chunk.to_vec()).collect(),
                interrupt_once: true,
                final_error: None,
                reads: 0,
            };
            let mut socket = std::net::TcpStream::connect(address).unwrap();
            if console {
                pump_console_input(&mut socket, &mut input, |_| {}).unwrap();
            } else {
                pump_input(&mut socket, &mut input, |_| {}).unwrap();
            }
            let received = server.join().unwrap();
            if console {
                assert_eq!(received, b"pwd\ncaf\xc3\xa9\0\rX\r\nend\r");
            } else {
                assert_eq!(received, chunks.concat());
            }
        }
    }

    #[test]
    fn console_input_preserves_consumed_cr_on_read_error_and_does_not_replay_write_errors() {
        let mut input = ConsoleChunks {
            chunks: [b"before\r".to_vec()].into(),
            interrupt_once: false,
            final_error: Some(std::io::ErrorKind::ConnectionReset),
            reads: 0,
        };
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).unwrap();
            bytes
        });
        let mut socket = std::net::TcpStream::connect(address).unwrap();
        let error = pump_console_input(&mut socket, &mut input, |_| {}).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
        assert_eq!(server.join().unwrap(), b"before\r");

        struct FailingWriter {
            bytes: Vec<u8>,
            limit: usize,
            failed: bool,
        }
        impl std::io::Write for FailingWriter {
            fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
                assert!(!self.failed, "failed writes must never be replayed");
                let count = buffer.len().min(self.limit - self.bytes.len());
                if count == 0 && !buffer.is_empty() {
                    self.failed = true;
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
                self.bytes.extend_from_slice(&buffer[..count]);
                Ok(count)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        for (bytes, limit, final_error, expected, reads) in [
            (&b"ab\r\n"[..], 1, None, &b"a"[..], 1),
            (
                &b"before\r"[..],
                6,
                Some(std::io::ErrorKind::ConnectionReset),
                &b"before"[..],
                2,
            ),
        ] {
            let mut input = ConsoleChunks {
                chunks: [bytes.to_vec()].into(),
                interrupt_once: false,
                final_error,
                reads: 0,
            };
            let mut output = FailingWriter {
                bytes: Vec::new(),
                limit,
                failed: false,
            };
            let error = copy_console_input(&mut input, &mut output).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
            assert_eq!(output.bytes, expected);
            assert_eq!(input.reads, reads);
        }
    }
}
