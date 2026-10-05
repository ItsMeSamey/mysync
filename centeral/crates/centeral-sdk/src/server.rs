use crate::framing::{read_json, read_json_with_budget, write_json, write_json_with_budget};
use crate::protocol::{Envelope, Request, Response, validate_app_id};
use crate::{Endpoint, Error, Result};
use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

pub trait Handler: Send + Sync + 'static {
    fn handle(&self, app_id: &str, request: Request) -> impl Future<Output = Response> + Send;
}

const MAX_CONNECTIONS: usize = 128;
const MAX_IN_FLIGHT_IPC_BYTES: usize = 64 * 1024 * 1024;
const CONNECTION_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const ENDPOINT_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);
const MAX_ENDPOINT_FILE_BYTES: u64 = 4 * 1024;
const RESPONSE_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

struct RemoveFileOnDrop(Option<PathBuf>);

impl RemoveFileOnDrop {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub struct Server<H> {
    listener: TcpListener,
    endpoint_path: PathBuf,
    _endpoint_lock: std::fs::File,
    token: String,
    handler: Arc<H>,
}

impl<H: Handler> Server<H> {
    pub async fn bind(endpoint_path: impl Into<PathBuf>, handler: H) -> Result<Self> {
        let endpoint_path = endpoint_path.into();
        if let Some(parent) = endpoint_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            tokio::fs::create_dir_all(parent).await?;
        }
        let endpoint_lock = acquire_endpoint_lock(&endpoint_path)?;
        if endpoint_is_live(&endpoint_path).await {
            return Err(Error::AlreadyRunning);
        }
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut secret = [0; 32];
        getrandom::fill(&mut secret).map_err(|error| std::io::Error::other(error.to_string()))?;
        let token = encode_hex(&secret);
        let endpoint = Endpoint {
            port: listener.local_addr()?.port(),
            token: token.clone(),
        };
        write_endpoint(&endpoint_path, &endpoint).await?;
        Ok(Self {
            listener,
            endpoint_path,
            _endpoint_lock: endpoint_lock,
            token,
            handler: Arc::new(handler),
        })
    }

    pub fn port(&self) -> Result<u16> {
        Ok(self.listener.local_addr()?.port())
    }

    pub async fn run(self) -> Result<()> {
        let io_bytes = Arc::new(Semaphore::new(MAX_IN_FLIGHT_IPC_BYTES));
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _ = connections.join_next(), if !connections.is_empty() => {},
                accepted = self.listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                    let (stream, _) = accepted?;
                    let token = self.token.clone();
                    let handler = self.handler.clone();
                    let io_bytes = io_bytes.clone();
                    // Server cancellation must close authenticated sockets and
                    // release their handlers before another account can start.
                    connections.spawn(async move {
                        let _ = serve_connection(stream, &token, handler, io_bytes).await;
                    });
                }
            }
        }
    }
}

fn acquire_endpoint_lock(endpoint_path: &Path) -> Result<std::fs::File> {
    let mut lock_path = endpoint_path.as_os_str().to_os_string();
    lock_path.push(".lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(std::path::PathBuf::from(lock_path))?;
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(file),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            Err(Error::AlreadyRunning)
        }
        Err(error) => Err(error.into()),
    }
}

impl<H> Drop for Server<H> {
    fn drop(&mut self) {
        let expected_port = self
            .listener
            .local_addr()
            .ok()
            .map(|address| address.port());
        let owns_endpoint = read_endpoint_sync(&self.endpoint_path).is_some_and(|endpoint| {
            Some(endpoint.port) == expected_port && endpoint.token == self.token
        });
        if owns_endpoint {
            let _ = std::fs::remove_file(&self.endpoint_path);
        }
    }
}

async fn serve_connection<H: Handler>(
    mut stream: TcpStream,
    token: &str,
    handler: Arc<H>,
    io_bytes: Arc<Semaphore>,
) -> Result<()> {
    loop {
        let (envelope, request_byte_permit): (Envelope, _) = match tokio::time::timeout(
            CONNECTION_IDLE_TIMEOUT,
            read_json_with_budget(&mut stream, &io_bytes),
        )
        .await
        {
            Ok(Ok(envelope)) => envelope,
            Err(_) => return Err(Error::Protocol("IPC connection timed out".into())),
            Ok(Err(Error::Io(error)))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::BrokenPipe
                ) =>
            {
                return Ok(());
            }
            Ok(Err(error)) => return Err(error),
        };
        let Envelope {
            token: provided_token,
            app_id,
            request,
        } = envelope;
        let response = if provided_token != token {
            drop(request);
            rejected("authentication", "invalid endpoint token")
        } else if !validate_app_id(&app_id) {
            drop(request);
            rejected("app_id", "invalid app id")
        } else if matches!(request, Request::Ping) {
            drop(request);
            Response::Pong
        } else {
            handler.handle(&app_id, request).await
        };
        // The decoded request has been consumed by the handler (or explicitly
        // dropped for rejected/Ping requests), so release its byte reservation
        // before reserving space for the response. Using one shared semaphore
        // avoids request/response budget deadlock.
        drop(request_byte_permit);
        let write_result = tokio::time::timeout(
            RESPONSE_WRITE_TIMEOUT,
            write_json_with_budget(&mut stream, &response, &io_bytes),
        )
        .await
        .map_err(|_| Error::Protocol("IPC response write timed out".into()))?;
        match write_result {
            Ok(()) => {}
            Err(Error::Protocol(_)) => {
                tokio::time::timeout(
                    RESPONSE_WRITE_TIMEOUT,
                    write_json_with_budget(
                        &mut stream,
                        &rejected(
                            "response_too_large",
                            "response exceeds the 16 MiB IPC frame limit; request a smaller range",
                        ),
                        &io_bytes,
                    ),
                )
                .await
                .map_err(|_| Error::Protocol("IPC response write timed out".into()))??;
            }
            Err(error) => return Err(error),
        }
    }
}

fn rejected(code: &str, message: &str) -> Response {
    Response::Error {
        code: code.into(),
        message: message.into(),
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn read_endpoint_sync(path: &Path) -> Option<Endpoint> {
    let file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_ENDPOINT_FILE_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_ENDPOINT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_ENDPOINT_FILE_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

async fn endpoint_is_live(path: &Path) -> bool {
    let probe = async {
        let file = tokio::fs::File::open(path).await.ok()?;
        if file.metadata().await.ok()?.len() > MAX_ENDPOINT_FILE_BYTES {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_ENDPOINT_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .await
            .ok()?;
        if bytes.len() as u64 > MAX_ENDPOINT_FILE_BYTES {
            return None;
        }
        let endpoint = serde_json::from_slice::<Endpoint>(&bytes).ok()?;
        if endpoint.port == 0
            || endpoint.token.len() != 64
            || !endpoint.token.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return None;
        }
        let mut stream = TcpStream::connect(("127.0.0.1", endpoint.port))
            .await
            .ok()?;
        let envelope = Envelope {
            token: endpoint.token,
            app_id: "centeral.sdk.probe".into(),
            request: Request::Ping,
        };
        write_json(&mut stream, &envelope).await.ok()?;
        Some(matches!(
            read_json::<_, Response>(&mut stream).await,
            Ok(Response::Pong)
        ))
    };
    matches!(
        tokio::time::timeout(ENDPOINT_PROBE_TIMEOUT, probe).await,
        Ok(Some(true))
    )
}

async fn write_endpoint(path: &Path, endpoint: &Endpoint) -> Result<()> {
    let bytes = serde_json::to_vec(endpoint)?;
    let mut temporary_file = None;
    for _ in 0..16 {
        let mut nonce = [0; 8];
        getrandom::fill(&mut nonce).map_err(|error| std::io::Error::other(error.to_string()))?;
        let temporary = path.with_extension(format!(
            "json.tmp-{}-{:016x}",
            std::process::id(),
            u64::from_le_bytes(nonce)
        ));
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        match options.open(&temporary).await {
            Ok(file) => {
                temporary_file = Some((temporary, file));
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let Some((temporary, file)) = temporary_file else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to create unique endpoint staging file",
        )
        .into());
    };
    use tokio::io::AsyncWriteExt;
    let mut cleanup = RemoveFileOnDrop::new(temporary.clone());
    // Keep the file newer than its cleanup guard so cancellation/error closes the
    // handle before unlinking the staging path on Windows.
    let mut file = file;
    file.write_all(&bytes).await?;
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    if let Err(error) = tokio::fs::rename(&temporary, path).await {
        #[cfg(windows)]
        {
            if error.kind() == std::io::ErrorKind::AlreadyExists
                || error.kind() == std::io::ErrorKind::PermissionDenied
            {
                tokio::fs::remove_file(path).await?;
                tokio::fs::rename(&temporary, path).await?;
                cleanup.disarm();
                return Ok(());
            }
        }
        return Err(error.into());
    }
    cleanup.disarm();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Notify;

    struct WaitingHandler {
        _owner: Arc<()>,
        entered: Arc<Notify>,
    }

    impl Handler for WaitingHandler {
        async fn handle(&self, _: &str, _: Request) -> Response {
            self.entered.notify_one();
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn server_shutdown_closes_authenticated_connections_and_pending_handlers() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint_path = temp.path().join("endpoint.json");
        let owner = Arc::new(());
        let weak = Arc::downgrade(&owner);
        let entered = Arc::new(Notify::new());
        let server = Server::bind(
            &endpoint_path,
            WaitingHandler {
                _owner: owner,
                entered: entered.clone(),
            },
        )
        .await
        .unwrap();
        let endpoint: Endpoint =
            serde_json::from_slice(&std::fs::read(&endpoint_path).unwrap()).unwrap();
        let task = tokio::spawn(server.run());
        let mut idle = TcpStream::connect(("127.0.0.1", endpoint.port))
            .await
            .unwrap();
        write_json(
            &mut idle,
            &Envelope {
                token: endpoint.token.clone(),
                app_id: "shutdown.test".into(),
                request: Request::Ping,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read_json::<_, Response>(&mut idle).await.unwrap(),
            Response::Pong
        ));
        let mut waiting = TcpStream::connect(("127.0.0.1", endpoint.port))
            .await
            .unwrap();
        write_json(
            &mut waiting,
            &Envelope {
                token: endpoint.token,
                app_id: "shutdown.test".into(),
                request: Request::WaitEvents {
                    after_sequence: 0,
                    limit: 1,
                    timeout_ms: 30_000,
                },
            },
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while weak.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
            let mut byte = [0];
            assert_eq!(idle.read(&mut byte).await.unwrap(), 0);
            assert_eq!(waiting.read(&mut byte).await.unwrap(), 0);
        })
        .await
        .expect("accepted IPC handlers outlived their server");
        assert!(!endpoint_path.exists());
    }
}
