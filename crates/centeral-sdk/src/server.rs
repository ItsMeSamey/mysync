#[cfg(not(test))]
use crate::framing::write_json_with_budget;
use crate::framing::{read_json, read_message_with_prefix_limit, write_json};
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
    /// An application-specific OS-authenticated route may reject its former
    /// caller-claimed raw app ID on the legacy local socket.
    fn permits_raw_app(&self, _app: &str) -> bool { true }
    /// Ordinary local SDK resource exchange is opt-in and kernel-authenticated.
    fn owned_resource_supported(&self) -> bool { false }
    #[cfg(all(target_os="linux",feature="owned-resource-unix"))]
    fn serve_owned_resource(&self, _connection:crate::OwnedResourceConnection, _runtime:&tokio::runtime::Handle)->Result<()>{
        Err(Error::Protocol("Ordinary application data endpoint unavailable".into()))
    }

    /// The returned object owns actual native execution controllers and must
    /// synchronously retire them in Drop (including connection-task abort).
    fn open_native_folder_session(
        &self,
        _app: &str,
        _context: crate::native_folder_session::NativeFolderSessionContext,
    ) -> impl Future<
        Output = Result<Box<dyn crate::native_folder_session::NativeFolderSessionHandler>>,
    > + Send {
        async {
            Err(Error::Rejected {
                code: crate::native_folder_session::NATIVE_FOLDER_UNSUPPORTED_CODE.into(),
                message: "Provider has no native folder execution session".into(),
            })
        }
    }

    fn vpn_incoming_packet_lane_admission(
        &self,
        _app: &str,
        _binding: &crate::vpn_packet_lane::IncomingVpnPacketBinding,
    ) -> impl Future<Output = Result<()>> + Send {
        async {
            Err(Error::Protocol(
                "Provider has no admitted incoming VPN packet path".into(),
            ))
        }
    }
    /// Called once before granting the stream. The weak witness expires only after
    /// the admitted handler, its stream and its registry lease leave scope.
    fn observe_incoming_lane_lifetime(
        &self,
        _app: &str,
        _binding: &crate::vpn_packet_lane::IncomingVpnPacketBinding,
        _lifetime: std::sync::Weak<()>,
    ) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }
    fn vpn_incoming_packet_lane_control(
        &self,
        _app: &str,
        _binding: &crate::vpn_packet_lane::IncomingVpnPacketBinding,
        _payload: Vec<u8>,
    ) -> impl Future<Output = Result<()>> + Send {
        async {
            Err(Error::Protocol(
                "Provider cannot reconcile incoming VPN controls".into(),
            ))
        }
    }
    fn vpn_incoming_packet_lane_send(
        &self,
        _app: &str,
        _binding: &crate::vpn_packet_lane::IncomingVpnPacketBinding,
        _payload: Vec<u8>,
    ) -> impl Future<Output = Response> + Send {
        async {
            Response::Error {
                code: "vpn_incoming_unsupported".into(),
                message: "Provider has no admitted incoming VPN packet path".into(),
            }
        }
    }

    fn handle(&self, app_id: &str, request: Request) -> impl Future<Output = Response> + Send;
    /// Positive binary peer capability is required; legacy handlers cannot silently fall back.
    fn vpn_packet_lane_admission(
        &self,
        _app: &str,
        _session: &str,
    ) -> impl Future<Output = Result<()>> + Send {
        async {
            Err(Error::Protocol(
                "Provider has no negotiated binary VPN packet path".into(),
            ))
        }
    }
    fn vpn_packet_lane_send(
        &self,
        _app: &str,
        _session: &str,
        _payload: Vec<u8>,
    ) -> impl Future<Output = Response> + Send {
        async {
            Response::Error {
                code: "vpn_binary_unsupported".into(),
                message: "Provider has no binary VPN packet path".into(),
            }
        }
    }
}

const MAX_CONNECTIONS: usize = 128;
const MAX_IN_FLIGHT_IPC_BYTES: usize = 64 * 1024 * 1024;
const CONNECTION_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const ENDPOINT_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);
const MAX_ENDPOINT_FILE_BYTES: u64 = 4 * 1024;
const RESPONSE_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

const ACCEPT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

async fn accept_with_retry<T, Accept, Accepted>(
    retry_at: &mut Option<tokio::time::Instant>,
    mut accept: Accept,
) -> std::io::Result<T>
where
    Accept: FnMut() -> Accepted,
    Accepted: Future<Output = std::io::Result<T>>,
{
    loop {
        if let Some(deadline) = *retry_at {
            tokio::time::sleep_until(deadline).await;
        }
        match accept().await {
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionAborted => {
                // A queued client can close before accept; the listener remains usable.
                *retry_at = Some(tokio::time::Instant::now() + ACCEPT_RETRY_DELAY);
            }
            result => {
                *retry_at = None;
                return result;
            }
        }
    }
}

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

/// Unique, pre-publication ownership of the existing SDK endpoint lock.
/// Acquire before opening/migrating Provider state. It cannot be cloned into
/// another Server. A separately retained handle may keep the same lock held
/// until the containing Provider's real storage/actor retirement.
pub struct EndpointReservation {
    endpoint_path: PathBuf,
    locks: Vec<Arc<std::fs::File>>,
}

/// Keeps the original reservation's OS lock held without authority to bind
/// or publish an endpoint. Dropping the final owner releases the exact lock.
#[derive(Clone)]
pub struct EndpointRetention {
    _locks: Vec<Arc<std::fs::File>>,
}

impl EndpointReservation {
    pub async fn reserve(endpoint_path: impl Into<PathBuf>) -> Result<Self> {
        let endpoint_path = endpoint_path.into();
        if let Some(parent) = endpoint_path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            tokio::fs::create_dir_all(parent).await?;
        }
        // Use the SAME lock as ordinary/older SDK Server::bind. Never create
        // a parallel lock namespace or treat a failed probe as authority.
        let lock = acquire_endpoint_lock(&endpoint_path)?;
        if endpoint_is_live(&endpoint_path).await {
            return Err(Error::AlreadyRunning);
        }
        Ok(Self { endpoint_path, locks: vec![Arc::new(lock)] })
    }

    /// Hold a separately acquired legacy endpoint lock through the same
    /// provider startup, live service, and actual storage retirement. Only
    /// the primary path may be published.
    pub async fn retain_legacy_endpoint(mut self, legacy: PathBuf) -> Result<Self> {
        let mut alias = Self::reserve(legacy).await?;
        self.locks.append(&mut alias.locks);
        Ok(self)
    }

    pub fn endpoint_path(&self) -> &Path {
        &self.endpoint_path
    }

    pub fn retain(&self) -> EndpointRetention {
        EndpointRetention { _locks: self.locks.clone() }
    }
}

pub struct Server<H> {
    listener: TcpListener,
    endpoint_path: PathBuf,
    _endpoint_locks: Vec<Arc<std::fs::File>>,
    token: String,
    handler: Arc<H>,
    owned_resources: crate::owned_resource_unix::OwnedResources,
    #[cfg(test)]
    test_transport: crate::framing::TestTransportMode,
}

impl<H: Handler> Server<H> {
    #[cfg(test)]
    pub(crate) fn with_test_transport(mut self, mode: crate::framing::TestTransportMode) -> Self {
        self.test_transport = mode;
        self
    }

    pub async fn bind(endpoint_path: impl Into<PathBuf>, handler: H) -> Result<Self> {
        Self::bind_reserved(EndpointReservation::reserve(endpoint_path).await?, handler).await
    }

    /// Consume the unique already-acquired endpoint reservation. Its exact
    /// path and lock cannot be substituted; an optional retention handle
    /// survives Server teardown until the containing owner truly retires.
    pub async fn bind_reserved(reservation: EndpointReservation, handler: H) -> Result<Self> {
        let EndpointReservation { endpoint_path, locks: endpoint_locks } = reservation;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut secret = [0; 32];
        getrandom::fill(&mut secret).map_err(|error| std::io::Error::other(error.to_string()))?;
        let token = encode_hex(&secret);
        let endpoint = Endpoint {
            port: listener.local_addr()?.port(),
            token: token.clone(),
        };
        let owned_resources=crate::owned_resource_unix::OwnedResources::bind(&endpoint_path,&endpoint,handler.owned_resource_supported());
        write_endpoint(&endpoint_path, &endpoint).await?;
        Ok(Self {
            listener,
            endpoint_path,
            _endpoint_locks: endpoint_locks,
            token,
            handler: Arc::new(handler),
            owned_resources,
            #[cfg(test)]
            test_transport: Default::default(),
        })
    }

    pub fn port(&self) -> Result<u16> {
        Ok(self.listener.local_addr()?.port())
    }

    pub async fn run(self) -> Result<()> {
        self.run_until(std::future::pending()).await
    }

    /// Stops accepting on shutdown and joins authenticated connection tasks
    /// before releasing the endpoint. Dropping this future is only a fallback
    /// cancellation request; callers requiring a barrier must await it.
    pub async fn run_until(mut self, shutdown: impl Future<Output = ()>) -> Result<()> {
        let io_bytes = Arc::new(Semaphore::new(MAX_IN_FLIGHT_IPC_BYTES));
        let packet_lanes = Arc::new(crate::vpn_packet_lane::LaneRegistry::default());
        let native_folder_sessions = Arc::new(Semaphore::new(
            crate::native_folder_session::MAX_NATIVE_FOLDER_SESSIONS,
        ));
        let mut connections = tokio::task::JoinSet::new();
        // Keep pacing across select cancellation when connection tasks finish.
        let mut accept_retry_at = None;
        tokio::pin!(shutdown);
        let result = loop {
            let owned_count=self.owned_resources.len();
            let ordinary_available=MAX_CONNECTIONS.saturating_sub(connections.len()+owned_count);
            let retention=EndpointRetention{_locks:self._endpoint_locks.clone()};
            tokio::select! {
                biased;
                _ = &mut shutdown => break Ok(()),
                _ = connections.join_next(), if !connections.is_empty() => {},
                result=self.owned_resources.step(self.handler.clone(),io_bytes.clone(),ordinary_available,retention)=>{
                    // An ordinary local listener or connection refusal never
                    // tears down the existing trusted control-plane server.
                    let _=result;
                },
                accepted = accept_with_retry(
                    &mut accept_retry_at,
                    || self.listener.accept(),
                ), if connections.len()+owned_count < MAX_CONNECTIONS => {
                    let (stream, _) = match accepted {
                        Ok(accepted) => accepted,
                        Err(error) => break Err(error.into()),
                    };
                    let token = self.token.clone();
                    let handler = self.handler.clone();
                    let io_bytes = io_bytes.clone();
                    let packet_lanes = packet_lanes.clone();
                    let native_folder_sessions = native_folder_sessions.clone();
                    #[cfg(test)]
                    let test_transport = self.test_transport;
                    connections.spawn(async move {
                        #[cfg(not(test))]
                        let _ = serve_connection(stream, &token, handler, io_bytes, packet_lanes, native_folder_sessions).await;
                        #[cfg(test)]
                        let _ = serve_connection(stream, &token, handler, io_bytes, packet_lanes, native_folder_sessions, test_transport).await;
                    });
                }
            }
        };
        tokio::join!(self.owned_resources.shutdown(), connections.shutdown());
        result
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
    packet_lanes: Arc<crate::vpn_packet_lane::LaneRegistry>,
    native_folder_sessions: Arc<Semaphore>,
    #[cfg(test)] test_transport: crate::framing::TestTransportMode,
) -> Result<()> {
    #[cfg(test)]
    if test_transport == crate::framing::TestTransportMode::NoDelay {
        stream.set_nodelay(true)?;
    }
    loop {
        let (envelope, request_byte_permit) =
            match tokio::time::timeout(CONNECTION_IDLE_TIMEOUT, async {
                let (body, permit) = read_message_with_prefix_limit(
                    &mut stream, &io_bytes,
                    Some((crate::compact_session_write::GUARDED_MAGIC,
                          crate::compact_session_write::MAX_GUARDED_BODY)),
                ).await?;
                Ok::<_, Error>((crate::compact_session_write::decode(body)?, permit))
            })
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
        let crate::compact_wait::WireEnvelope {
            accept_events_compact_v1,
            offer_session_write_compact_v1,
            offer_guarded_session_write_compact_v1,
            offer_native_folder_actions_v1,
            token: provided_token,
            app_id,
            request,
        } = envelope;
        if provided_token == token && validate_app_id(&app_id) && !handler.permits_raw_app(&app_id) {
            drop(request_byte_permit);
            tokio::time::timeout(RESPONSE_WRITE_TIMEOUT, write_json(&mut stream,
                &rejected("typed_app_required", "Application requires its typed local endpoint")))
                .await.map_err(|_| Error::Protocol("IPC response write timed out".into()))??;
            return Ok(());
        }
        let announce_compact_writes =
            offer_session_write_compact_v1 && matches!(&request, Request::Ping);
        let announce_guarded_compact_writes =
            offer_guarded_session_write_compact_v1 && matches!(&request, Request::Ping);
        if provided_token == token
            && validate_app_id(&app_id)
            && let Request::OpenNativeFolderSession { context } = request
        {
            drop(request_byte_permit);
            let admission = match native_folder_sessions.clone().try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => {
                    tokio::time::timeout(
                        RESPONSE_WRITE_TIMEOUT,
                        write_json(
                            &mut stream,
                            &rejected(
                                crate::native_folder_session::NATIVE_FOLDER_CAPACITY_CODE,
                                "native folder controller capacity reached",
                            ),
                        ),
                    )
                    .await
                    .map_err(|_| Error::Protocol("IPC response write timed out".into()))??;
                    return Ok(());
                }
            };
            let owner = match handler.open_native_folder_session(&app_id, context).await {
                Ok(owner) => owner,
                Err(error) => {
                    // No internal paths, principals or account data in transport diagnostics.
                    let code = match error {
                        Error::Rejected { code, .. }
                            if code
                                == crate::native_folder_session::NATIVE_FOLDER_UNSUPPORTED_CODE =>
                        {
                            code
                        }
                        _ => "native_folder_admission".into(),
                    };
                    tokio::time::timeout(
                        RESPONSE_WRITE_TIMEOUT,
                        write_json(
                            &mut stream,
                            &rejected(&code, "native folder controller was not admitted"),
                        ),
                    )
                    .await
                    .map_err(|_| Error::Protocol("IPC response write timed out".into()))??;
                    return Ok(());
                }
            };
            return crate::native_folder_session::serve(
                stream,
                owner,
                io_bytes,
                admission,
                offer_native_folder_actions_v1,
            )
            .await;
        }
        if provided_token == token
            && validate_app_id(&app_id)
            && let Request::BindIncomingVpnPacketLane { binding } = request
        {
            drop(request_byte_permit);
            return crate::vpn_packet_lane::serve(
                stream,
                handler,
                app_id,
                binding,
                packet_lanes,
                io_bytes,
            )
            .await;
        }
        if provided_token == token
            && validate_app_id(&app_id)
            && let Request::BindVpnPacketLane { binding } = request
        {
            drop(request_byte_permit);
            return crate::vpn_packet_lane::serve(
                stream,
                handler,
                app_id,
                binding,
                packet_lanes,
                io_bytes,
            )
            .await;
        }
        let compact = accept_events_compact_v1 && matches!(&request, Request::WaitEvents { .. });
        let response = if provided_token != token {
            drop(request);
            rejected("authentication", "invalid endpoint token")
        } else if !validate_app_id(&app_id) {
            drop(request);
            rejected("app_id", "invalid app id")
        } else if matches!(request, Request::Ping) {
            drop(request);
            Response::Pong
        } else if matches!(&request, Request::WaitDesktopStatusRevision { .. }) {
            // The dedicated observation is a single request/response exchange.
            // EOF, an error or premature pipelining cancels it without waiting
            // for the deadline, and releases the service's ephemeral wait slot.
            let mut next = [0u8; 1];
            tokio::select! {
                response = handler.handle(&app_id, request) => response,
                _ = stream.peek(&mut next) => return Ok(()),
            }
        } else {
            handler.handle(&app_id, request).await
        };
        // The decoded request has been consumed by the handler (or explicitly
        // dropped for rejected/Ping requests), so release its byte reservation
        // before reserving space for the response. Using one shared semaphore
        // avoids request/response budget deadlock.
        drop(request_byte_permit);
        let response = crate::compact_session_write::Reply {
            ordinary: crate::compact_wait::WireResponse {
                response: &response,
                compact,
            },
            announce: announce_compact_writes,
            announce_guarded: announce_guarded_compact_writes,
        };
        #[cfg(not(test))]
        let write_result = tokio::time::timeout(
            RESPONSE_WRITE_TIMEOUT,
            write_json_with_budget(&mut stream, &response, &io_bytes),
        )
        .await
        .map_err(|_| Error::Protocol("IPC response write timed out".into()))?;
        #[cfg(test)]
        let write_result = tokio::time::timeout(
            RESPONSE_WRITE_TIMEOUT,
            crate::framing::write_json_with_budget_test(
                &mut stream,
                &response,
                &io_bytes,
                test_transport,
            ),
        )
        .await
        .map_err(|_| Error::Protocol("IPC response write timed out".into()))?;
        match write_result {
            Ok(()) => {}
            Err(Error::Protocol(_)) => {
                #[cfg(not(test))]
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
                #[cfg(test)]
                tokio::time::timeout(
                    RESPONSE_WRITE_TIMEOUT,
                    crate::framing::write_json_with_budget_test(
                        &mut stream,
                        &rejected(
                            "response_too_large",
                            "response exceeds the 16 MiB IPC frame limit; request a smaller range",
                        ),
                        &io_bytes,
                        test_transport,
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
    struct ReservationHandler;
    impl Handler for ReservationHandler {
        async fn handle(&self, _app: &str, _request: Request) -> Response {
            Response::Pong
        }
    }

    #[tokio::test]
    async fn endpoint_reservation_blocks_legacy_bind_before_publication() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint = temp.path().join("endpoint.json");
        let reservation = EndpointReservation::reserve(&endpoint).await.unwrap();
        assert!(!endpoint.exists());
        assert!(matches!(EndpointReservation::reserve(&endpoint).await, Err(Error::AlreadyRunning)));
        // Ordinary existing SDK bind shares the exact same lock, so does
        // not even reach a socket bind when a Provider is still starting.
        assert!(matches!(Server::bind(&endpoint, ReservationHandler).await, Err(Error::AlreadyRunning)));
        let retained = reservation.retain();
        drop(reservation); // cancelled startup, cleanup still owns retention
        assert!(matches!(EndpointReservation::reserve(&endpoint).await, Err(Error::AlreadyRunning)));
        assert!(!endpoint.exists());
        drop(retained);
        let next = EndpointReservation::reserve(&endpoint).await.unwrap();
        drop(next);
        assert!(!endpoint.exists());
    }

    #[tokio::test]
    async fn retained_legacy_endpoint_is_held_until_original_storage_retires() {
        let temp = tempfile::tempdir().unwrap();
        let primary = temp.path().join("current/endpoint.json");
        let legacy = temp.path().join("legacy/endpoint.json");
        let old = EndpointReservation::reserve(&legacy).await.unwrap();
        let candidate = EndpointReservation::reserve(&primary).await.unwrap();
        assert!(matches!(candidate.retain_legacy_endpoint(legacy.clone()).await, Err(Error::AlreadyRunning)));
        drop(old);
        let reservation = EndpointReservation::reserve(&primary).await.unwrap()
            .retain_legacy_endpoint(legacy.clone()).await.unwrap();
        let retained = reservation.retain();
        let server = Server::bind_reserved(reservation, ReservationHandler).await.unwrap();
        assert!(primary.is_file() && !legacy.exists());
        drop(server);
        for path in [&primary, &legacy] {
            assert!(matches!(EndpointReservation::reserve(path).await, Err(Error::AlreadyRunning)));
        }
        drop(retained);
        let _current=EndpointReservation::reserve(&primary).await.unwrap();
        let _old=EndpointReservation::reserve(&legacy).await.unwrap();
    }

    #[tokio::test]
    async fn endpoint_retention_outlives_exact_bound_server() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint = temp.path().join("endpoint.json");
        let reservation = EndpointReservation::reserve(&endpoint).await.unwrap();
        let retained = reservation.retain();
        let server = Server::bind_reserved(reservation, ReservationHandler).await.unwrap();
        assert!(endpoint.is_file());
        assert!(matches!(EndpointReservation::reserve(&endpoint).await, Err(Error::AlreadyRunning)));
        drop(server);
        assert!(!endpoint.exists());
        // IPC retired, but not the Provider's remaining actor/storage owner.
        assert!(matches!(EndpointReservation::reserve(&endpoint).await, Err(Error::AlreadyRunning)));
        drop(retained);
        let next = EndpointReservation::reserve(&endpoint).await.unwrap();
        drop(next);
    }

    use super::*;
    use tokio::sync::Notify;

    #[tokio::test(start_paused = true)]
    async fn aborted_accepts_retry_until_a_connection_is_available() {
        let attempts = std::cell::Cell::new(0);
        let started = tokio::time::Instant::now();
        let mut retry_at = None;
        let accepted = accept_with_retry(&mut retry_at, || {
            let attempt = attempts.get();
            attempts.set(attempt + 1);
            std::future::ready(if attempt < 2 {
                Err(std::io::ErrorKind::ConnectionAborted.into())
            } else {
                Ok(7u8)
            })
        })
        .await
        .unwrap();
        assert_eq!(accepted, 7);
        assert_eq!(attempts.get(), 3);
        assert!(started.elapsed() >= ACCEPT_RETRY_DELAY * 2);
        assert_eq!(retry_at, None);
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_accept_errors_are_returned_without_retry() {
        let attempts = std::cell::Cell::new(0);
        let mut retry_at = None;
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            accept_with_retry::<(), _, _>(&mut retry_at, || {
                attempts.set(attempts.get() + 1);
                std::future::ready(Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "terminal accept failure",
                )))
            }),
        )
        .await
        .expect("terminal accept error was retried")
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), "terminal accept failure");
        assert_eq!(attempts.get(), 1);
        assert_eq!(retry_at, None);
    }

    #[tokio::test(start_paused = true)]
    async fn accept_retry_deadline_survives_select_cancellation() {
        let attempts = std::cell::Cell::new(0);
        let started = tokio::time::Instant::now();
        let mut retry_at = None;
        {
            let accepting = accept_with_retry::<(), _, _>(&mut retry_at, || {
                attempts.set(attempts.get() + 1);
                std::future::ready(Err(std::io::ErrorKind::ConnectionAborted.into()))
            });
            tokio::pin!(accepting);
            tokio::select! {
                biased;
                result = &mut accepting => panic!("unexpected accept result: {result:?}"),
                _ = tokio::time::sleep(ACCEPT_RETRY_DELAY / 2) => {}
            }
        }
        assert_eq!(attempts.get(), 1);
        let deadline = retry_at.expect("aborted accept did not retain its retry deadline");
        {
            let accepting = accept_with_retry(&mut retry_at, || {
                attempts.set(attempts.get() + 1);
                std::future::ready(Ok(7u8))
            });
            tokio::pin!(accepting);
            tokio::select! {
                biased;
                result = &mut accepting => panic!("retry bypassed its deadline: {result:?}"),
                _ = tokio::time::sleep(ACCEPT_RETRY_DELAY / 4) => {}
            }
        }
        assert_eq!(attempts.get(), 1);
        assert_eq!(retry_at, Some(deadline));
        tokio::time::sleep_until(deadline).await;
        let accepted = tokio::time::timeout(
            std::time::Duration::from_millis(1),
            accept_with_retry(&mut retry_at, || {
                attempts.set(attempts.get() + 1);
                std::future::ready(Ok(7u8))
            }),
        )
        .await
        .expect("retained retry deadline was restarted")
        .unwrap();
        assert_eq!(accepted, 7);
        assert_eq!(attempts.get(), 2);
        assert!(started.elapsed() >= ACCEPT_RETRY_DELAY);
        assert_eq!(retry_at, None);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_during_accept_backoff_starts_no_further_attempt() {
        let attempts = std::cell::Cell::new(0);
        let started = tokio::time::Instant::now();
        let mut retry_at = None;
        {
            let accepting = accept_with_retry::<(), _, _>(&mut retry_at, || {
                attempts.set(attempts.get() + 1);
                std::future::ready(Err(std::io::ErrorKind::ConnectionAborted.into()))
            });
            tokio::pin!(accepting);
            tokio::select! {
                biased;
                _ = tokio::time::sleep(ACCEPT_RETRY_DELAY / 2) => {}
                result = &mut accepting => panic!("unexpected accept result: {result:?}"),
            }
        }
        assert_eq!(attempts.get(), 1);
        assert!(started.elapsed() < ACCEPT_RETRY_DELAY);
    }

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

    #[tokio::test]
    async fn desktop_status_wait_disconnect_cancels_exact_authenticated_handler(){
        struct CancelHandler{entered:Arc<Notify>,retired:Arc<Notify>}
        struct Pending(Arc<Notify>);
        impl Drop for Pending{fn drop(&mut self){self.0.notify_one();}}
        impl Handler for CancelHandler{
            async fn handle(&self,_:&str,request:Request)->Response{
                assert!(matches!(request,Request::WaitDesktopStatusRevision{after:Some(1),timeout_ms:30_000}));
                let _pending=Pending(self.retired.clone());
                self.entered.notify_one();
                std::future::pending().await
            }
        }
        let root=tempfile::tempdir().unwrap();
        let endpoint_path=root.path().join("endpoint.json");
        let entered=Arc::new(Notify::new());
        let retired=Arc::new(Notify::new());
        let server=Server::bind(&endpoint_path,CancelHandler{entered:entered.clone(),retired:retired.clone()}).await.unwrap();
        let endpoint:Endpoint=serde_json::from_slice(&std::fs::read(&endpoint_path).unwrap()).unwrap();
        let task=tokio::spawn(server.run());
        let mut waiting=TcpStream::connect(("127.0.0.1",endpoint.port)).await.unwrap();
        write_json(&mut waiting,&Envelope{token:endpoint.token,app_id:"com.centeral.desktop.qt".into(),
            request:Request::WaitDesktopStatusRevision{after:Some(1),timeout_ms:30_000}}).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2),entered.notified()).await.unwrap();
        drop(waiting);
        tokio::time::timeout(std::time::Duration::from_secs(2),retired.notified()).await.expect("status waiter survived disconnect");
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!endpoint_path.exists());
    }

    struct PollLatch {
        released: std::sync::Mutex<bool>,
        changed: std::sync::Condvar,
    }

    impl PollLatch {
        fn wait(&self) {
            let released = self.released.lock().unwrap();
            // Fail safe: even a failed test cannot strand an executor worker.
            drop(
                self.changed
                    .wait_timeout_while(released, std::time::Duration::from_secs(5), |released| {
                        !*released
                    })
                    .unwrap(),
            );
        }

        fn release(&self) {
            *self.released.lock().unwrap() = true;
            self.changed.notify_all();
        }
    }

    struct ReleasePollOnDrop(Arc<PollLatch>);

    impl Drop for ReleasePollOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    struct BlockingPollHandler {
        _owner: Arc<()>,
        entered: Arc<Notify>,
        latch: Arc<PollLatch>,
    }

    impl Handler for BlockingPollHandler {
        async fn handle(&self, _: &str, _: Request) -> Response {
            self.entered.notify_one();
            self.latch.wait();
            std::future::pending().await
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn graceful_shutdown_joins_an_authenticated_handler_still_in_poll() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint_path = temp.path().join("endpoint.json");
        let owner = Arc::new(());
        let weak = Arc::downgrade(&owner);
        let entered = Arc::new(Notify::new());
        let latch = Arc::new(PollLatch {
            released: std::sync::Mutex::new(false),
            changed: std::sync::Condvar::new(),
        });
        let release = ReleasePollOnDrop(latch.clone());
        let server = Server::bind(
            &endpoint_path,
            BlockingPollHandler {
                _owner: owner,
                entered: entered.clone(),
                latch,
            },
        )
        .await
        .unwrap();
        let endpoint: Endpoint =
            serde_json::from_slice(&std::fs::read(&endpoint_path).unwrap()).unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let observed = Arc::new(Notify::new());
        let observed_stop = observed.clone();
        let mut task = tokio::spawn(server.run_until(async move {
            let _ = stopped.await;
            observed_stop.notify_one();
        }));
        let mut stream = TcpStream::connect(("127.0.0.1", endpoint.port))
            .await
            .unwrap();
        write_json(
            &mut stream,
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
        stop.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), observed.notified())
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut task)
                .await
                .is_err(),
            "server returned before its running handler was destroyed"
        );
        assert!(weak.upgrade().is_some());
        assert!(endpoint_path.exists());
        let replacement = Server::bind(
            &endpoint_path,
            WaitingHandler {
                _owner: Arc::new(()),
                entered: Arc::new(Notify::new()),
            },
        )
        .await;
        assert!(matches!(replacement, Err(Error::AlreadyRunning)));

        drop(release);
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        // No yield loop: completion itself must establish child destruction.
        assert!(weak.upgrade().is_none());
        assert!(!endpoint_path.exists());
        let mut byte = [0];
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), stream.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        let replacement = Server::bind(
            &endpoint_path,
            WaitingHandler {
                _owner: Arc::new(()),
                entered: Arc::new(Notify::new()),
            },
        )
        .await
        .unwrap();
        replacement.run_until(std::future::ready(())).await.unwrap();
        assert!(!endpoint_path.exists());
    }

    #[tokio::test]
    async fn graceful_shutdown_observes_a_signal_sent_before_the_first_poll() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint_path = temp.path().join("endpoint.json");
        let owner = Arc::new(());
        let weak = Arc::downgrade(&owner);
        let server = Server::bind(
            &endpoint_path,
            WaitingHandler {
                _owner: owner,
                entered: Arc::new(Notify::new()),
            },
        )
        .await
        .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        stop.send(()).unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            server.run_until(async move {
                let _ = stopped.await;
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(weak.upgrade().is_none());
        assert!(!endpoint_path.exists());
    }
}
