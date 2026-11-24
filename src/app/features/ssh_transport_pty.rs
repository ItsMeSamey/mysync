//! Explicit PTY or command-stream sessions with one owned reader/writer task.
#![forbid(unsafe_code)]

use centeral_sdk::OwnedLocalForward;
use centeral_sdk::terminal_stream::{
    self, ClientFrame, PROTOCOL, ServerFrame, TerminalSize, VERSION,
};
use centeralssh_core::{HostRecord, SshEngine};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;

const INPUT_QUEUE: usize = 32;
const OUTPUT_QUEUE: usize = 32;
pub const MAX_INPUT_BYTES: usize = terminal_stream::MAX_DATA_BYTES;
const CLEANUP_BUDGET: Duration = Duration::from_secs(15);
const NEGOTIATION_BUDGET: Duration = Duration::from_secs(15);

/// Wire mode comes only from the advertised record; no content sniffing or fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionMode {
    Pty,
    CommandStream,
}

impl SessionMode {
    pub fn from_protocol(protocol: Option<&str>) -> Result<Self, String> {
        match protocol {
            None => Ok(Self::CommandStream),
            Some(PROTOCOL) => Ok(Self::Pty),
            Some(_) => Err("This shell advertises an unsupported terminal protocol".into()),
        }
    }
}

/// Synchronous admission serializes data, EOF and close. Successful admission
/// means queued locally; it never proves delivery or remote execution.
struct InputAdmission {
    mode: SessionMode,
    sender: mpsc::Sender<ClientFrame>,
    ended: std::sync::Mutex<bool>,
}

impl InputAdmission {
    fn new(mode: SessionMode, sender: mpsc::Sender<ClientFrame>) -> Self {
        Self {
            mode,
            sender,
            ended: std::sync::Mutex::new(false),
        }
    }

    fn send(&self, bytes: Vec<u8>) -> Result<(), String> {
        let ended = self
            .ended
            .lock()
            .map_err(|_| "The terminal input state is unavailable".to_owned())?;
        if *ended {
            return Err("The terminal input stream has closed".into());
        }
        if bytes.len() > MAX_INPUT_BYTES {
            return Err("Input is too large; send at most 64 KiB at a time".into());
        }
        if bytes.is_empty() {
            return Ok(());
        }
        enqueue(&self.sender, ClientFrame::Input(bytes))
    }

    fn finish(&self) -> Result<(), String> {
        if self.mode != SessionMode::CommandStream {
            return Err("Only command streams support finishing the input stream".into());
        }
        let mut ended = self
            .ended
            .lock()
            .map_err(|_| "The terminal input state is unavailable".to_owned())?;
        if *ended {
            return Err("The terminal input stream has closed".into());
        }
        // Failed queue admission leaves the operation available for explicit retry.
        enqueue(&self.sender, ClientFrame::EndInput)?;
        *ended = true;
        Ok(())
    }

    fn close(&self) {
        // Poison means a prior admission panicked; closing must still be permanent.
        *self.ended.lock().unwrap_or_else(|error| error.into_inner()) = true;
    }
}

#[derive(Clone, Debug, Default)]
pub struct Completion {
    pub io_error: Option<String>,
    pub cleanup_error: Option<String>,
    pub exit_code: Option<i32>,
    pub cancelled: bool,
}

#[derive(Clone)]
pub enum Event {
    Output(Vec<u8>),
    /// Only the command input failed. Remote output is still being drained.
    InputEnded {
        error: String,
    },
    TransportEnded {
        exit_code: Option<i32>,
        io_error: Option<String>,
        cancelled: bool,
    },
    Finished(Completion),
}

impl std::fmt::Debug for Event {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Output(bytes) => formatter.debug_tuple("Output").field(&bytes.len()).finish(),
            Self::InputEnded { error } => formatter
                .debug_struct("InputEnded")
                .field("error", error)
                .finish(),
            Self::TransportEnded {
                exit_code,
                io_error,
                cancelled,
            } => formatter
                .debug_struct("TransportEnded")
                .field("exit_code", exit_code)
                .field("io_error", io_error)
                .field("cancelled", cancelled)
                .finish(),
            Self::Finished(completion) => {
                formatter.debug_tuple("Finished").field(completion).finish()
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct OpenFailure {
    pub message: String,
    pub cleanup: Option<Arc<Session>>,
}

impl From<String> for OpenFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            cleanup: None,
        }
    }
}

impl std::fmt::Display for OpenFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

enum Worker {
    Running(JoinHandle<Completion>),
    Joined(Completion),
}

pub struct Session {
    pub serial: u64,
    mode: SessionMode,
    input: Arc<InputAdmission>,
    dimensions: watch::Sender<TerminalSize>,
    stop: watch::Sender<bool>,
    events: Mutex<mpsc::Receiver<Event>>,
    worker: Mutex<Worker>,
    forward: Arc<OwnedLocalForward>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Session")
            .field("serial", &self.serial)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

impl Session {
    pub async fn open(
        serial: u64,
        engine: &SshEngine,
        host: &HostRecord,
        columns: usize,
        rows: usize,
    ) -> Result<Arc<Self>, OpenFailure> {
        let mode = SessionMode::from_protocol(host.terminal_protocol.as_deref())?;
        let size = dimensions(columns, rows)?;
        let forward = Arc::new(
            match mode {
                SessionMode::Pty => engine.connect_terminal(host).await,
                // The native editor displays the submitted line. Requesting local
                // echo suppresses only the managed Bash host's duplicate echo;
                // output from other shells is left unchanged.
                SessionMode::CommandStream => engine.connect_with_local_echo(host, true).await,
            }
            .map_err(|error| OpenFailure::from(error.to_string()))?,
        );
        let result = negotiate(&forward, mode, size).await;
        let socket = match result {
            Ok(socket) => socket,
            Err(message) => {
                let completion = Completion {
                    io_error: Some(message.clone()),
                    cleanup_error: close_forward(&forward).await.err(),
                    ..Completion::default()
                };
                let cleanup = completion.cleanup_error.is_some().then(|| {
                    let (input, _) = mpsc::channel(1);
                    let input = Arc::new(InputAdmission::new(mode, input));
                    input.close();
                    let (_, events) = mpsc::channel(1);
                    let (dimensions, _) = watch::channel(size);
                    let (stop, _) = watch::channel(false);
                    Arc::new(Self {
                        serial,
                        mode,
                        input,
                        dimensions,
                        stop,
                        events: Mutex::new(events),
                        worker: Mutex::new(Worker::Joined(completion)),
                        forward,
                    })
                });
                return Err(OpenFailure { message, cleanup });
            }
        };
        let (input, commands) = mpsc::channel(INPUT_QUEUE);
        let input = Arc::new(InputAdmission::new(mode, input));
        let (event_sender, events) = mpsc::channel(OUTPUT_QUEUE);
        let (dimensions, resized) = watch::channel(size);
        let (stop, stopped) = watch::channel(false);
        let owned_forward = forward.clone();
        let owned_input = input.clone();
        let worker = tokio::spawn(async move {
            let (cancelled, result) = match mode {
                SessionMode::Pty => {
                    relay(socket, commands, resized, stopped.clone(), &event_sender).await
                }
                SessionMode::CommandStream => {
                    relay_command_stream(
                        socket,
                        commands,
                        stopped.clone(),
                        &event_sender,
                        &owned_input,
                    )
                    .await
                }
            };
            // Remote EOF/error closes admission before potentially slow cleanup.
            owned_input.close();
            let (exit_code, io_error) = match result {
                Ok(code) => (code, None),
                Err(error) => (None, Some(error)),
            };
            let cleanup_error = notify_and_cleanup(
                &event_sender,
                stopped.clone(),
                Event::TransportEnded {
                    exit_code,
                    io_error: io_error.clone(),
                    cancelled,
                },
                close_forward(&owned_forward),
            )
            .await;
            let completion = Completion {
                io_error,
                cleanup_error,
                exit_code,
                cancelled,
            };
            // Settlement cannot wait on a page subscription removed by logout.
            let mut cancelled = stopped;
            tokio::select! {
                result = event_sender.send(Event::Finished(completion.clone())) => { let _ = result; }
                () = wait_stopped(&mut cancelled) => {}
            }
            completion
        });
        Ok(Arc::new(Self {
            serial,
            mode,
            input,
            dimensions,
            stop,
            events: Mutex::new(events),
            worker: Mutex::new(Worker::Running(worker)),
            forward,
        }))
    }

    /// Accept each input once, in UI event order, or reject the whole input
    /// before it enters the bounded queue.
    pub fn send(&self, bytes: Vec<u8>) -> Result<(), String> {
        self.input.send(bytes)
    }

    pub fn mode(&self) -> SessionMode {
        self.mode
    }

    /// Queue one ordered write EOF. Output remains readable until remote EOF.
    /// This is not a terminal Ctrl-D event and is unavailable for PTY sessions.
    pub fn finish_input(&self) -> Result<(), String> {
        self.input.finish()
    }

    pub fn resize(&self, columns: usize, rows: usize) -> Result<(), String> {
        if self.mode != SessionMode::Pty {
            return Err("Command streams do not support remote resizing".into());
        }
        let size = dimensions(columns, rows)?;
        // Reflow can emit many intermediate sizes; retain only the newest size.
        self.dimensions.send_if_modified(|current| {
            if *current == size {
                false
            } else {
                *current = size;
                true
            }
        });
        Ok(())
    }

    pub async fn next_event(&self) -> Option<Event> {
        self.events.lock().await.recv().await
    }

    pub async fn close(&self) -> Completion {
        self.input.close();
        let _ = self.stop.send(true);
        let mut worker = self.worker.lock().await;
        let completion = match &mut *worker {
            Worker::Running(task) => match task.await {
                Ok(completion) => completion,
                Err(error) => Completion {
                    io_error: Some(format!("The terminal worker stopped: {error}")),
                    cleanup_error: close_forward(&self.forward).await.err(),
                    cancelled: true,
                    ..Completion::default()
                },
            },
            Worker::Joined(completion) => return completion.clone(),
        };
        *worker = Worker::Joined(completion.clone());
        completion
    }

    /// Retry settlement of this exact forward without reconnecting or resending.
    pub async fn retry_cleanup(&self) -> Completion {
        let mut completion = self.close().await;
        if completion.cleanup_error.is_some() {
            completion.cleanup_error = close_forward(&self.forward).await.err();
            *self.worker.lock().await = Worker::Joined(completion.clone());
        }
        completion
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Normal route changes retain the owner; logout/window close joins it.
        self.input.close();
        let _ = self.stop.send(true);
    }
}

fn dimensions(columns: usize, rows: usize) -> Result<TerminalSize, String> {
    TerminalSize {
        columns: u16::try_from(columns).map_err(|_| "The terminal is too wide")?,
        rows: u16::try_from(rows).map_err(|_| "The terminal is too tall")?,
    }
    .validate()
    .map_err(|error| error.to_string())
}

fn enqueue(input: &mpsc::Sender<ClientFrame>, frame: ClientFrame) -> Result<(), String> {
    input.try_send(frame).map_err(|error| match error {
        mpsc::error::TrySendError::Full(_) => {
            "Terminal input is busy; this input was not sent".into()
        }
        mpsc::error::TrySendError::Closed(_) => "The terminal input stream has closed".into(),
    })
}

async fn negotiate(
    forward: &OwnedLocalForward,
    mode: SessionMode,
    size: TerminalSize,
) -> Result<TcpStream, String> {
    let record = forward.record();
    let address = record
        .host
        .parse::<std::net::IpAddr>()
        .map_err(|_| "Centeral returned an invalid local terminal address".to_owned())?;
    if !address.is_loopback() {
        return Err("Centeral returned a non-loopback terminal endpoint".into());
    }
    tokio::time::timeout(NEGOTIATION_BUDGET, async {
        let mut socket = TcpStream::connect((address, record.port))
            .await
            .map_err(|error| error.to_string())?;
        socket
            .set_nodelay(true)
            .map_err(|error| error.to_string())?;
        if mode == SessionMode::Pty {
            handshake(&mut socket, size).await?;
        }
        Ok(socket)
    })
    .await
    .map_err(|_| match mode {
        SessionMode::Pty => "The remote terminal did not become ready".to_owned(),
        SessionMode::CommandStream => "The command stream connection timed out".to_owned(),
    })?
}

async fn handshake(socket: &mut TcpStream, size: TerminalSize) -> Result<(), String> {
    terminal_stream::write_client_frame(
        socket,
        &ClientFrame::Hello {
            version: VERSION,
            size,
        },
    )
    .await
    .map_err(|error| error.to_string())?;
    match terminal_stream::read_server_frame(socket)
        .await
        .map_err(|error| error.to_string())?
    {
        Some(ServerFrame::Ready {
            version,
            size: accepted,
        }) if version == VERSION && accepted == size => Ok(()),
        Some(ServerFrame::Error { message }) => Err(message),
        Some(_) => {
            Err("The remote shell did not confirm the requested terminal mode and size".into())
        }
        None => Err("The remote shell closed before terminal readiness".into()),
    }
}

async fn close_forward(forward: &OwnedLocalForward) -> Result<(), String> {
    tokio::time::timeout(CLEANUP_BUDGET, forward.close())
        .await
        .map_err(|_| "Remote shell cleanup is not yet confirmed".to_owned())?
        .map_err(|error| error.to_string())
}

async fn notify_and_cleanup(
    output: &mpsc::Sender<Event>,
    mut stopped: watch::Receiver<bool>,
    notice: Event,
    cleanup: impl std::future::Future<Output = Result<(), String>>,
) -> Option<String> {
    let notify = async {
        tokio::select! {
            result = output.send(notice) => { let _ = result; }
            () = wait_stopped(&mut stopped) => {}
        }
    };
    // A slow view must not postpone local/remote cleanup. Joining both keeps
    // the output/ended/finished order while cancellation can release the notice.
    let ((), result) = tokio::join!(notify, cleanup);
    result.err()
}

async fn wait_stopped(stopped: &mut watch::Receiver<bool>) {
    loop {
        if *stopped.borrow() {
            return;
        }
        if stopped.changed().await.is_err() {
            return;
        }
    }
}

async fn relay(
    socket: TcpStream,
    mut commands: mpsc::Receiver<ClientFrame>,
    mut resized: watch::Receiver<TerminalSize>,
    mut stopped: watch::Receiver<bool>,
    output: &mpsc::Sender<Event>,
) -> (bool, Result<Option<i32>, String>) {
    let (mut read, mut write) = socket.into_split();
    let receive = async {
        loop {
            // This framing future remains alive across all writes/resizes. It
            // is cancelled only when this entire connection is closing forever.
            match terminal_stream::read_server_frame(&mut read)
                .await
                .map_err(|error| error.to_string())?
            {
                Some(ServerFrame::Output(bytes)) => output
                    .send(Event::Output(bytes))
                    .await
                    .map_err(|_| "The terminal view closed before output was drained".to_owned())?,
                Some(ServerFrame::Exited { code }) => return Ok(code),
                Some(ServerFrame::Error { message }) => return Err(message),
                Some(ServerFrame::Ready { .. }) => {
                    return Err("The remote terminal repeated its readiness frame".into());
                }
                None => return Err("The terminal connection ended without an exit status".into()),
            }
        }
    };
    let transmit = async {
        loop {
            let frame = tokio::select! {
                command = commands.recv() => match command {
                    Some(frame) => frame,
                    None => return Err::<(), String>("The terminal input owner closed unexpectedly".into()),
                },
                changed = resized.changed() => {
                    changed.map_err(|_| "The terminal resize owner closed unexpectedly".to_owned())?;
                    ClientFrame::Resize(*resized.borrow_and_update())
                }
            };
            // EndInput represents one canonical EOF-key event. It does not
            // half-close the stream: later input and resize frames remain valid.
            // A complete frame is committed once. Read events never restart it.
            terminal_stream::write_client_frame(&mut write, &frame)
                .await
                .map_err(|error| error.to_string())?;
        }
    };
    tokio::pin!(receive, transmit);
    tokio::select! {
        result = &mut receive => (false, result),
        result = &mut transmit => (false, result.map(|()| None)),
        () = wait_stopped(&mut stopped) => (true, Ok(None)),
    }
}

/// Legacy hosts already merge their stdout/stderr onto this raw stream. The
/// protocol has no remote exit status, resize, or terminal-control framing.
async fn relay_command_stream(
    socket: TcpStream,
    commands: mpsc::Receiver<ClientFrame>,
    stopped: watch::Receiver<bool>,
    output: &mpsc::Sender<Event>,
    input: &InputAdmission,
) -> (bool, Result<Option<i32>, String>) {
    let (read, write) = socket.into_split();
    relay_command_stream_io(read, write, commands, stopped, output, input).await
}

async fn relay_command_stream_io<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    mut read: R,
    mut write: W,
    mut commands: mpsc::Receiver<ClientFrame>,
    mut stopped: watch::Receiver<bool>,
    output: &mpsc::Sender<Event>,
    input: &InputAdmission,
) -> (bool, Result<Option<i32>, String>) {
    let receive = async {
        let mut buffer = [0; 16 * 1024];
        loop {
            let count = read
                .read(&mut buffer)
                .await
                .map_err(|error| error.to_string())?;
            if count == 0 {
                return Ok(None);
            }
            output
                .send(Event::Output(buffer[..count].to_vec()))
                .await
                .map_err(|_| "The terminal view closed before output was drained".to_owned())?;
        }
    };
    let transmit = async move {
        loop {
            match commands.recv().await {
                Some(ClientFrame::Input(bytes)) => {
                    write
                        .write_all(&bytes)
                        .await
                        .map_err(|error| error.to_string())?;
                }
                Some(ClientFrame::EndInput) => {
                    // A command-stream EOF is an actual write-half close. It is
                    // ordered behind every accepted line and must not cancel read.
                    write.shutdown().await.map_err(|error| error.to_string())?;
                    return std::future::pending::<Result<(), String>>().await;
                }
                Some(_) => return Err("Terminal frames cannot be sent to a command stream".into()),
                None => return Err("The terminal input owner closed unexpectedly".into()),
            }
        }
    };
    tokio::pin!(receive);
    let mut transmit = Box::pin(transmit);
    let write_error = tokio::select! {
        result = &mut receive => return (false, result),
        result = &mut transmit => result.err().unwrap_or_else(|| "The command input ended unexpectedly".into()),
        () = wait_stopped(&mut stopped) => return (true, Ok(None)),
    };
    // Input failure does not prove output EOF. Keep this exact receive future
    // alive, including any buffered bytes or a pending output-queue send.
    input.close();
    // Releasing the completed writer closes the write half; a server waiting
    // for input EOF can then emit its final output. The read half stays owned.
    drop(transmit);
    let notice = output.send(Event::InputEnded {
        error: write_error.clone(),
    });
    tokio::pin!(notice);
    let mut notice_sent = false;
    loop {
        tokio::select! {
            result = &mut receive => {
                let error = match result {
                    Ok(_) => write_error,
                    Err(read_error) => format!("{write_error}; terminal output: {read_error}"),
                };
                return (false, Err(error));
            }
            _ = &mut notice, if !notice_sent => notice_sent = true,
            () = wait_stopped(&mut stopped) => return (true, Err(write_error)),
        }
        // The notice is advisory and must not hold output completion/cleanup
        // behind a full view queue. Actual EOF carries the same retained error
        // in TransportEnded/Finished if it supersedes the pending notice.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn full_event_queue_does_not_postpone_cleanup_on_normal_exit() {
        let (output, mut events) = mpsc::channel(1);
        output.send(Event::Output(b"tail".to_vec())).await.unwrap();
        let (_stop, stopped) = watch::channel(false);
        let (began, entered) = tokio::sync::oneshot::channel();
        let mut settled = Box::pin(notify_and_cleanup(
            &output,
            stopped,
            Event::TransportEnded {
                exit_code: Some(0),
                io_error: None,
                cancelled: false,
            },
            async move {
                began.send(()).unwrap();
                Ok(())
            },
        ));
        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::select! {
                result = entered => result.unwrap(),
                _ = &mut settled => panic!("notice must wait behind queued output"),
            }
        })
        .await
        .expect("cleanup starts while the view is stalled");
        assert!(matches!(events.recv().await, Some(Event::Output(bytes)) if bytes == b"tail"));
        assert_eq!(settled.await, None);
        assert!(matches!(
            events.recv().await,
            Some(Event::TransportEnded {
                exit_code: Some(0),
                cancelled: false,
                ..
            })
        ));
    }

    async fn sockets() -> (TcpStream, TcpStream) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        (client, server)
    }

    #[tokio::test]
    async fn readiness_requires_exact_requested_size_before_any_input() {
        let (mut client, mut server) = sockets().await;
        let size = TerminalSize {
            columns: 80,
            rows: 24,
        };
        let server = async {
            assert_eq!(
                terminal_stream::read_client_frame(&mut server)
                    .await
                    .unwrap(),
                Some(ClientFrame::Hello {
                    version: VERSION,
                    size
                })
            );
            terminal_stream::write_server_frame(
                &mut server,
                &ServerFrame::Ready {
                    version: VERSION,
                    size: TerminalSize {
                        columns: 81,
                        rows: 24,
                    },
                },
            )
            .await
            .unwrap();
        };
        let (result, ()) = tokio::join!(handshake(&mut client, size), server);
        assert!(result.unwrap_err().contains("mode and size"));
    }

    #[tokio::test]
    async fn eof_key_preserves_later_input_output_and_actual_exit_code() {
        let (client, mut server) = sockets().await;
        let (send, commands) = mpsc::channel(3);
        let (_stop, stopped) = watch::channel(false);
        let (_size, resized) = watch::channel(TerminalSize {
            columns: 80,
            rows: 24,
        });
        let (output, mut events) = mpsc::channel(4);
        send.send(ClientFrame::Input(b"request\r".to_vec()))
            .await
            .unwrap();
        send.send(ClientFrame::EndInput).await.unwrap();
        send.send(ClientFrame::Input(b"after-eof\r".to_vec()))
            .await
            .unwrap();
        let peer = async {
            assert_eq!(
                terminal_stream::read_client_frame(&mut server)
                    .await
                    .unwrap(),
                Some(ClientFrame::Input(b"request\r".to_vec()))
            );
            assert_eq!(
                terminal_stream::read_client_frame(&mut server)
                    .await
                    .unwrap(),
                Some(ClientFrame::EndInput)
            );
            assert_eq!(
                terminal_stream::read_client_frame(&mut server)
                    .await
                    .unwrap(),
                Some(ClientFrame::Input(b"after-eof\r".to_vec()))
            );
            terminal_stream::write_server_frame(
                &mut server,
                &ServerFrame::Output(b"tail\r\n".to_vec()),
            )
            .await
            .unwrap();
            terminal_stream::write_server_frame(
                &mut server,
                &ServerFrame::Exited { code: Some(7) },
            )
            .await
            .unwrap();
        };
        let (result, ()) = tokio::join!(relay(client, commands, resized, stopped, &output), peer);
        assert_eq!(result, (false, Ok(Some(7))));
        assert!(matches!(events.recv().await, Some(Event::Output(bytes)) if bytes == b"tail\r\n"));
    }

    #[tokio::test]
    async fn explicit_stop_unblocks_backpressured_output_and_joins() {
        let (client, mut server) = sockets().await;
        let (_send, commands) = mpsc::channel(1);
        let (stop, stopped) = watch::channel(false);
        let (_size, resized) = watch::channel(TerminalSize {
            columns: 80,
            rows: 24,
        });
        let (output, _events) = mpsc::channel(1);
        output.send(Event::Output(vec![0])).await.unwrap();
        terminal_stream::write_server_frame(
            &mut server,
            &ServerFrame::Output(b"queued output".to_vec()),
        )
        .await
        .unwrap();
        stop.send(true).unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            relay(client, commands, resized, stopped, &output),
        )
        .await
        .unwrap();
        assert_eq!(result, (true, Ok(None)));
    }

    #[tokio::test]
    async fn unframed_or_missing_exit_is_reported_instead_of_normal_completion() {
        let (client, server) = sockets().await;
        drop(server);
        let (_send, commands) = mpsc::channel(1);
        let (_stop, stopped) = watch::channel(false);
        let (_size, resized) = watch::channel(TerminalSize {
            columns: 80,
            rows: 24,
        });
        let (output, _events) = mpsc::channel(1);
        let result = relay(client, commands, resized, stopped, &output).await;
        assert!(!result.0);
        assert!(result.1.unwrap_err().contains("without an exit status"));
    }

    #[test]
    fn mode_admission_is_explicit_and_has_no_unknown_protocol_fallback() {
        assert_eq!(
            SessionMode::from_protocol(None),
            Ok(SessionMode::CommandStream)
        );
        assert_eq!(
            SessionMode::from_protocol(Some(PROTOCOL)),
            Ok(SessionMode::Pty)
        );
        for protocol in ["", "centeral.pty.v2", "command-stream", "CENTERAL.PTY.V1"] {
            assert!(SessionMode::from_protocol(Some(protocol)).is_err());
        }
    }

    #[test]
    fn command_input_eof_is_once_and_after_previously_admitted_bytes() {
        let (sender, mut commands) = mpsc::channel(4);
        let input = InputAdmission::new(SessionMode::CommandStream, sender);
        input.send(b"first\n".to_vec()).unwrap();
        input.send(b"second\n".to_vec()).unwrap();
        input.finish().unwrap();
        assert!(input.finish().is_err());
        assert!(input.send(b"late\n".to_vec()).is_err());
        assert!(input.send(Vec::new()).is_err());
        assert_eq!(
            commands.try_recv().unwrap(),
            ClientFrame::Input(b"first\n".to_vec())
        );
        assert_eq!(
            commands.try_recv().unwrap(),
            ClientFrame::Input(b"second\n".to_vec())
        );
        assert_eq!(commands.try_recv().unwrap(), ClientFrame::EndInput);
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn failed_eof_admission_keeps_input_open_until_explicit_retry() {
        let (sender, mut commands) = mpsc::channel(1);
        let input = InputAdmission::new(SessionMode::CommandStream, sender);
        input.send(b"first\n".to_vec()).unwrap();
        assert!(input.finish().unwrap_err().contains("busy"));
        assert_eq!(
            commands.try_recv().unwrap(),
            ClientFrame::Input(b"first\n".to_vec())
        );
        input.send(b"second\n".to_vec()).unwrap();
        assert_eq!(
            commands.try_recv().unwrap(),
            ClientFrame::Input(b"second\n".to_vec())
        );
        input.finish().unwrap();
        assert_eq!(commands.try_recv().unwrap(), ClientFrame::EndInput);
        assert!(input.send(b"third\n".to_vec()).is_err());
    }

    #[test]
    fn pty_rejects_stream_eof_and_close_permanently_stops_admission() {
        let (sender, mut commands) = mpsc::channel(2);
        let input = InputAdmission::new(SessionMode::Pty, sender);
        assert!(input.finish().unwrap_err().contains("Only command streams"));
        input.send(b"still-open".to_vec()).unwrap();
        assert_eq!(
            commands.try_recv().unwrap(),
            ClientFrame::Input(b"still-open".to_vec())
        );
        input.close();
        assert!(input.send(b"late".to_vec()).is_err());
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn oversized_command_input_is_rejected_without_closing_admission() {
        let (sender, mut commands) = mpsc::channel(1);
        let input = InputAdmission::new(SessionMode::CommandStream, sender);
        assert!(input.send(vec![b'x'; MAX_INPUT_BYTES + 1]).is_err());
        assert!(commands.try_recv().is_err());
        input.send(b"short\n".to_vec()).unwrap();
        assert_eq!(
            commands.try_recv().unwrap(),
            ClientFrame::Input(b"short\n".to_vec())
        );
    }

    #[tokio::test]
    async fn command_stream_preserves_exact_bytes_without_protocol_prefix() {
        let (client, mut server) = sockets().await;
        let (sender, commands) = mpsc::channel(2);
        let input = InputAdmission::new(SessionMode::CommandStream, sender);
        let (_stop, stopped) = watch::channel(false);
        let (output, mut events) = mpsc::channel(8);
        let sent = "literal \u{1b}[31m λ\r\n".as_bytes().to_vec();
        let expected = b"stdout\n\xe2\x82\xac stderr\r\n\x1b[0m".to_vec();
        input.send(sent.clone()).unwrap();
        let peer = async {
            let mut received = vec![0; sent.len()];
            server.read_exact(&mut received).await.unwrap();
            assert_eq!(
                received, sent,
                "no PTY Hello or input framing may precede raw bytes"
            );
            for chunk in expected.chunks(2) {
                server.write_all(chunk).await.unwrap();
                tokio::task::yield_now().await;
            }
            server.shutdown().await.unwrap();
        };
        let collect = async {
            let mut received = Vec::new();
            while received.len() < expected.len() {
                match events.recv().await {
                    Some(Event::Output(bytes)) => received.extend(bytes),
                    other => panic!("unexpected raw output event: {other:?}"),
                }
            }
            received
        };
        let (result, (), received) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                relay_command_stream(client, commands, stopped, &output, &input),
                peer,
                collect
            )
        })
        .await
        .unwrap();
        assert_eq!(result, (false, Ok(None)), "raw EOF has no remote exit code");
        assert_eq!(received, expected);
    }

    #[tokio::test]
    async fn command_stream_write_eof_drains_all_later_output() {
        let (client, mut server) = sockets().await;
        let (sender, commands) = mpsc::channel(3);
        let input = InputAdmission::new(SessionMode::CommandStream, sender);
        let (_stop, stopped) = watch::channel(false);
        let (output, mut events) = mpsc::channel(1);
        input.send(b"first\n".to_vec()).unwrap();
        input.send(b"second\n".to_vec()).unwrap();
        input.finish().unwrap();
        let expected = vec![b'T'; 65_537];
        let peer = async {
            let mut received = Vec::new();
            server.read_to_end(&mut received).await.unwrap();
            assert_eq!(received, b"first\nsecond\n");
            // This output starts only AFTER the peer observed the client's EOF.
            for chunk in expected.chunks(4093) {
                server.write_all(chunk).await.unwrap();
            }
            server.shutdown().await.unwrap();
        };
        let collect = async {
            let mut received = Vec::new();
            while received.len() < expected.len() {
                match events.recv().await {
                    Some(Event::Output(bytes)) => received.extend(bytes),
                    other => panic!("unexpected tail event: {other:?}"),
                }
                tokio::task::yield_now().await;
            }
            received
        };
        let (result, (), received) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                relay_command_stream(client, commands, stopped, &output, &input),
                peer,
                collect
            )
        })
        .await
        .unwrap();
        assert_eq!(result, (false, Ok(None)));
        assert_eq!(
            received, expected,
            "write EOF must not cancel or time-limit the read tail"
        );
    }

    #[tokio::test]
    async fn command_stream_stop_releases_a_full_output_queue() {
        let (client, mut server) = sockets().await;
        let (sender, commands) = mpsc::channel(1);
        let input = InputAdmission::new(SessionMode::CommandStream, sender);
        let (stop, stopped) = watch::channel(false);
        let (output, _events) = mpsc::channel(1);
        output
            .send(Event::Output(b"occupied".to_vec()))
            .await
            .unwrap();
        server.write_all(b"blocked-output").await.unwrap();
        let mut relay = Box::pin(relay_command_stream(
            client, commands, stopped, &output, &input,
        ));
        // Poll to pending with the queue still full, then stop the owned relay.
        std::future::poll_fn(|cx| {
            assert!(relay.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        stop.send(true).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), relay)
                .await
                .unwrap(),
            (true, Ok(None))
        );
    }

    struct FailingWriter {
        shutdown_only: bool,
        released: Arc<std::sync::atomic::AtomicBool>,
    }

    impl AsyncWrite for FailingWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.shutdown_only {
                std::task::Poll::Ready(Ok(bytes.len()))
            } else {
                std::task::Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "fixture input failure",
                )))
            }
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "fixture input failure",
            )))
        }
    }

    impl Drop for FailingWriter {
        fn drop(&mut self) {
            self.released
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }

    struct ReadFailureAtEof<R> {
        inner: R,
        fail: bool,
    }

    impl<R: AsyncRead + Unpin> AsyncRead for ReadFailureAtEof<R> {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buffer: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let this = self.get_mut();
            let before = buffer.filled().len();
            match std::pin::Pin::new(&mut this.inner).poll_read(cx, buffer) {
                std::task::Poll::Ready(Ok(())) if this.fail && before == buffer.filled().len() => {
                    std::task::Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "fixture output failure",
                    )))
                }
                result => result,
            }
        }
    }

    #[tokio::test]
    async fn command_input_failure_keeps_delayed_output_and_both_errors() {
        for (shutdown_only, read_fails) in [(false, false), (true, false), (false, true)] {
            let (read, mut peer) = tokio::io::duplex(64);
            let read = ReadFailureAtEof {
                inner: read,
                fail: read_fails,
            };
            let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let write = FailingWriter {
                shutdown_only,
                released: released.clone(),
            };
            let (sender, commands) = mpsc::channel(2);
            let input = InputAdmission::new(SessionMode::CommandStream, sender);
            input.send(b"requested\n".to_vec()).unwrap();
            if shutdown_only {
                input.finish().unwrap();
            }
            let (_stop, stopped) = watch::channel(false);
            let (output, mut events) = mpsc::channel(1);
            let (may_send_tail, input_failed) = tokio::sync::oneshot::channel();
            let expected = b"stdout after input failure\n\xe2\x82\xac stderr tail\n";
            let peer = async {
                input_failed.await.unwrap();
                assert!(
                    released.load(std::sync::atomic::Ordering::Acquire),
                    "failed writer must release its half before tail starts"
                );
                for part in expected.chunks(3) {
                    peer.write_all(part).await.unwrap();
                    tokio::task::yield_now().await;
                }
                peer.shutdown().await.unwrap();
            };
            let collect = async {
                match events.recv().await {
                    Some(Event::InputEnded { error }) => assert_eq!(error, "fixture input failure"),
                    other => panic!("expected input-only failure, got {other:?}"),
                }
                assert!(input.send(b"must-not-resend\n".to_vec()).is_err());
                assert!(input.finish().is_err());
                may_send_tail.send(()).unwrap();
                let mut received = Vec::new();
                while received.len() < expected.len() {
                    match events.recv().await {
                        Some(Event::Output(bytes)) => received.extend(bytes),
                        other => panic!("input failure must not end output: {other:?}"),
                    }
                }
                received
            };
            let (result, (), received) = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(
                    relay_command_stream_io(read, write, commands, stopped, &output, &input),
                    peer,
                    collect
                )
            })
            .await
            .unwrap();
            assert!(!result.0);
            let error = result.1.unwrap_err();
            assert!(error.starts_with("fixture input failure"));
            assert_eq!(error.contains("fixture output failure"), read_fails);
            assert_eq!(
                received, expected,
                "input failure cannot truncate later stdout/stderr bytes"
            );
        }
    }

    #[tokio::test]
    async fn failed_input_notice_does_not_block_full_queue_cancellation() {
        let (read, _peer) = tokio::io::duplex(64);
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let write = FailingWriter {
            shutdown_only: false,
            released: released.clone(),
        };
        let (sender, commands) = mpsc::channel(1);
        let input = InputAdmission::new(SessionMode::CommandStream, sender);
        input.send(b"requested\n".to_vec()).unwrap();
        let (stop, stopped) = watch::channel(false);
        let (output, _events) = mpsc::channel(1);
        output
            .send(Event::Output(b"queued output".to_vec()))
            .await
            .unwrap();
        let mut relay = Box::pin(relay_command_stream_io(
            read, write, commands, stopped, &output, &input,
        ));
        std::future::poll_fn(|cx| {
            assert!(relay.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(
            input.send(b"late\n".to_vec()).is_err(),
            "admission closes before a notice can enter the full queue"
        );
        assert!(released.load(std::sync::atomic::Ordering::Acquire));
        stop.send(true).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), relay)
            .await
            .unwrap();
        assert_eq!(result, (true, Err("fixture input failure".into())));
    }

    #[test]
    fn invalid_dimensions_are_rejected_before_negotiation() {
        assert!(dimensions(0, 24).is_err());
        assert!(dimensions(80, 0).is_err());
        assert!(dimensions(usize::MAX, 24).is_err());
    }
}
