//! An actual native folder controller's retained, serial IPC connection.
//!
//! Desktop authentication remains the existing OS-user/bearer boundary, not
//! isolation between caller-supplied app IDs. The Provider's admitted handler
//! must additionally bind its real principal, account, generation and bundles.
//! No heartbeat, reconnect, replay, or generic completion publication exists.
use crate::folder_run::{
    CompletedFolderView, FolderRunBundle, FolderRunCompletion, NativeFolderBinding,
};
use crate::folder_run::{FolderActionCounts, NativeFolderActionKey};
use crate::framing::{read_json, read_json_with_budget, write_json, write_json_with_budget};
use crate::protocol::{Request, Response};
use crate::{Client, Endpoint, Error, Result};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Retained connections share the existing 128-connection budget, but cannot
/// consume all of it. This quota is acquired only after ordinary authentication.
pub(crate) const MAX_NATIVE_FOLDER_SESSIONS: usize = 16;
/// The admitted handler must enforce this bound on its actual attachment map.
pub const MAX_NATIVE_FOLDER_ATTACHMENTS: usize = 64;
/// Only this explicit rejection establishes lack of this capability. An old
/// daemon's unknown request/EOF, permission denial or timeout does not do so.
pub const NATIVE_FOLDER_UNSUPPORTED_CODE: &str = "native_folder_unsupported";
/// Known pre-Begin capacity refusal, never a substitute for identity/ACL checks.
pub const NATIVE_FOLDER_CAPACITY_CODE: &str = "native_folder_capacity";
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(30);
const FRAME_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeFolderSessionContext {
    pub account_public_key: String,
    pub provider_instance: String,
}

/// Used only by the initial read-only capability probe, before any retained
/// session open/Begin/data attempt. Neither unavailable reason grants access.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NativeFolderCapability {
    Available(NativeFolderSessionContext),
    ReportingUnavailable(NativeFolderCapabilityUnavailable),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeFolderCapabilityUnavailable {
    ExplicitUnsupported,
    /// EOF/reset while reading the probe; not proof of a particular version.
    ResponseUnavailable,
}

pub(crate) fn capability_probe_result(
    result: Result<NativeFolderSessionContext>,
) -> Result<NativeFolderCapability> {
    match result {
        Ok(context) => Ok(NativeFolderCapability::Available(context)),
        Err(Error::Rejected { code, .. }) if code == NATIVE_FOLDER_UNSUPPORTED_CODE => {
            Ok(NativeFolderCapability::ReportingUnavailable(
                NativeFolderCapabilityUnavailable::ExplicitUnsupported,
            ))
        }
        Err(Error::Io(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
            ) =>
        {
            Ok(NativeFolderCapability::ReportingUnavailable(
                NativeFolderCapabilityUnavailable::ResponseUnavailable,
            ))
        }
        Err(error) => Err(error),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeFolderPeerTarget {
    pub account_public_key: String,
    pub device_id: String,
    pub generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum NativeCompletedPeerState {
    Unavailable {
        reason: String,
    },
    Running {
        peer_age_ms: u64,
    },
    Completed {
        view: CompletedFolderView,
        peer_age_ms: u64,
    },
}

/// One bounded observation, not a lease, live filesystem status or peer ACK.
/// The caller records receipt time locally; query elapsed is not a remote clock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeCompletedCheck {
    pub attachment_incarnation: String,
    pub bundle: FolderRunBundle,
    pub target: NativeFolderPeerTarget,
    pub local: Option<CompletedFolderView>,
    pub local_age_ms: Option<u64>,
    pub peer: NativeCompletedPeerState,
    pub query_elapsed_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeFolderActionCheck {
    pub report: NativeCompletedCheck,
    pub action_counts: Option<FolderActionCounts>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum NativeFolderSessionCommand {
    Attach {
        binding: NativeFolderBinding,
    },
    Begin {
        attachment_incarnation: String,
    },
    BeginWithActions {
        attachment_incarnation: String,
    },
    CheckWithActions {
        attachment_incarnation: String,
        target: NativeFolderPeerTarget,
    },
    Request {
        attachment_incarnation: String,
        request: Box<Request>,
    },
    Complete {
        attachment_incarnation: String,
        completion: Option<FolderRunCompletion>,
    },
    Retire {
        attachment_incarnation: String,
    },
    Targets {
        attachment_incarnation: String,
    },
    Check {
        attachment_incarnation: String,
        target: NativeFolderPeerTarget,
    },
    Close,
}

/// An ordinary data rejection need not retire a still-current executor (for
/// example an expected missing-file probe). Only the admitted handler decides
/// that identity/admission has ended. Retirement is terminal and never retried.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeFolderSessionReply {
    pub response: Response,
    pub retired: bool,
}

impl NativeFolderSessionReply {
    pub fn continuing(response: Response) -> Self {
        Self {
            response,
            retired: false,
        }
    }
    pub fn retired(response: Response) -> Self {
        Self {
            response,
            retired: true,
        }
    }
}

/// The Provider constructs this only after authenticating the opening envelope.
/// It owns real execution controllers and run guards. Its Drop implementation
/// MUST synchronously close admission/retire every controller, including when
/// the server task is aborted. Never substitute a reporting-only lifetime token.
///
/// Dispatch must validate the immutable principal/context, exact bundle and
/// active run on every operation, limit attachments, and route only permitted
/// bundle data requests. It must not forward arbitrary nested requests through
/// an unrestricted Handler. Legacy-writer uncertainty remains authoritative.
pub trait NativeFolderSessionHandler: Send + 'static {
    /// Only the authenticated retained opener negotiates this extension.
    fn enable_action_counts(&mut self) -> bool {
        false
    }

    /// Read-only capability for authenticated embedded folder sessions.
    fn enable_action_checks(&mut self) -> bool {
        false
    }

    /// Optional embedding cancellation fence for Binder death/foreground stop.
    /// It revokes this same owner's admission/observations without waiting for
    /// a busy dispatch mutex. It must preserve active-work uncertainty and must
    /// not claim worker join. Embeddings requiring the fence reject None.
    fn retirement_handle(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        None
    }

    fn dispatch(
        &mut self,
        command: NativeFolderSessionCommand,
    ) -> Pin<Box<dyn Future<Output = NativeFolderSessionReply> + Send + '_>>;
}

/// One controller may retain this behind an Arc<tokio::sync::Mutex<_>> and
/// serialize all of its attachment runs. Dropping it closes the socket. Closing
/// the socket retires Provider observations; it does not join local file workers.
/// The controller must separately cancel/join those workers before completion.
pub struct NativeFolderSession {
    app_id: String,
    endpoint: Endpoint,
    stream: Option<TcpStream>,
    abort: NativeFolderSessionAbort,
    action_counts: bool,
}

/// Nonblocking cancellation of this exact connection, including while another
/// task owns its mutex. This is not a filesystem worker join acknowledgement.
#[derive(Clone)]
pub struct NativeFolderSessionAbort(Arc<AbortState>);

struct AbortState {
    socket: std::net::TcpStream,
    closed: AtomicBool,
}

impl NativeFolderSessionAbort {
    pub fn abort(&self) {
        self.0.closed.store(true, Ordering::Release);
        let _ = self.0.socket.shutdown(std::net::Shutdown::Both);
    }
    pub fn is_closed(&self) -> bool {
        self.0.closed.load(Ordering::Acquire)
    }
}

struct CancelExchange {
    abort: NativeFolderSessionAbort,
    armed: bool,
}

impl Drop for CancelExchange {
    fn drop(&mut self) {
        if self.armed {
            self.abort.abort();
        }
    }
}

impl Drop for NativeFolderSession {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

impl NativeFolderSession {
    pub(crate) async fn open(
        app_id: String,
        endpoint: Endpoint,
        context: NativeFolderSessionContext,
        offer_actions: bool,
    ) -> Result<Self> {
        let operation = async {
            let mut stream = TcpStream::connect(("127.0.0.1", endpoint.port)).await?;
            stream.set_nodelay(true)?;
            write_json(
                &mut stream,
                &crate::compact_wait::WireEnvelope {
                    offer_native_folder_actions_v1: offer_actions,
                    accept_events_compact_v1: false,
                    offer_session_write_compact_v1: false,
                    offer_guarded_session_write_compact_v1: false,
                    token: endpoint.token.clone(),
                    app_id: app_id.clone(),
                    request: Request::OpenNativeFolderSession { context },
                },
            )
            .await?;
            let response: Response = read_json(&mut stream).await?;
            let action_counts =
                offer_actions && matches!(response, Response::NativeFolderActionsReady);
            if !action_counts {
                require_applied(response)?;
            }
            let socket = stream.into_std()?;
            let abort = NativeFolderSessionAbort(Arc::new(AbortState {
                socket: socket.try_clone()?,
                closed: AtomicBool::new(false),
            }));
            let stream = TcpStream::from_std(socket)?;
            Ok(Self {
                app_id,
                endpoint,
                stream: Some(stream),
                abort,
                action_counts,
            })
        };
        tokio::time::timeout(EXCHANGE_TIMEOUT, operation)
            .await
            .map_err(|_| Error::Protocol("native folder session opening timed out".into()))?
    }

    pub fn is_closed(&self) -> bool {
        self.stream.is_none() || self.abort.is_closed()
    }

    pub fn abort_handle(&self) -> NativeFolderSessionAbort {
        self.abort.clone()
    }

    /// A fresh metadata connection to this session's ORIGINAL authenticated
    /// Provider. It never reads an endpoint file or follows a replacement. The
    /// engine must still perform its ordinary account/resource identity checks.
    pub async fn metadata_client(&self) -> Result<Client> {
        if self.is_closed() {
            return Err(Error::Protocol("native folder session is closed".into()));
        }
        let client =
            Client::connect_to_endpoint(self.app_id.clone(), self.endpoint.clone()).await?;
        if self.is_closed() {
            return Err(Error::Protocol(
                "native folder session was cancelled".into(),
            ));
        }
        Ok(client)
    }

    /// Synchronous local closure; no unknown request is retried. Provider EOF
    /// retirement and local filesystem worker joining are separate observations.
    pub fn disconnect(&mut self) {
        self.abort.abort();
        self.stream = None;
    }

    async fn exchange(&mut self, command: NativeFolderSessionCommand) -> Result<Response> {
        if self.abort.is_closed() {
            return Err(Error::Protocol("native folder session is closed".into()));
        }
        // Move ownership out before the first await. Cancellation drops the
        // stream rather than returning a partly consumed frame to a successor.
        let mut stream = self
            .stream
            .take()
            .ok_or_else(|| Error::Protocol("native folder session is closed".into()))?;
        let mut cancellation = CancelExchange {
            abort: self.abort.clone(),
            armed: true,
        };
        let reply = tokio::time::timeout(EXCHANGE_TIMEOUT, async {
            write_json(&mut stream, &command).await?;
            read_json::<_, NativeFolderSessionReply>(&mut stream).await
        })
        .await
        .map_err(|_| Error::Protocol("native folder session request timed out".into()))??;
        if reply.retired {
            return match reply.response {
                Response::Error { code, message } => Err(Error::Rejected { code, message }),
                Response::Applied if matches!(command, NativeFolderSessionCommand::Close) => {
                    Ok(Response::Applied)
                }
                _ => Err(Error::Protocol("native folder session retired".into())),
            };
        }
        if self.abort.is_closed() {
            return Err(Error::Protocol(
                "native folder session was cancelled".into(),
            ));
        }
        self.stream = Some(stream);
        cancellation.armed = false;
        match reply.response {
            Response::Error { code, message } => Err(Error::Rejected { code, message }),
            response => Ok(response),
        }
    }

    async fn applied(&mut self, command: NativeFolderSessionCommand) -> Result<()> {
        let response = self.exchange(command).await?;
        if let Err(error) = require_applied(response) {
            self.disconnect();
            return Err(error);
        }
        Ok(())
    }

    pub async fn attach(&mut self, binding: NativeFolderBinding) -> Result<()> {
        self.applied(NativeFolderSessionCommand::Attach { binding })
            .await
    }
    pub async fn begin(&mut self, attachment_incarnation: &str) -> Result<()> {
        self.applied(NativeFolderSessionCommand::Begin {
            attachment_incarnation: attachment_incarnation.into(),
        })
        .await
    }
    pub async fn begin_with_actions(
        &mut self,
        attachment_incarnation: &str,
    ) -> Result<Option<NativeFolderActionKey>> {
        if !self.action_counts {
            self.begin(attachment_incarnation).await?;
            return Ok(None);
        }
        match self
            .exchange(NativeFolderSessionCommand::BeginWithActions {
                attachment_incarnation: attachment_incarnation.into(),
            })
            .await?
        {
            Response::NativeFolderActionKey(key) => Ok(key),
            _ => {
                self.disconnect();
                Err(Error::Protocol(
                    "unexpected native folder Begin reply".into(),
                ))
            }
        }
    }
    /// Actual engine requests, admitted against this attachment's exact bundle.
    /// Metadata outside that bundle uses an ordinary independently authorized
    /// Client; a failed data request must never fall back to that Client.
    pub async fn request(
        &mut self,
        attachment_incarnation: &str,
        request: Request,
    ) -> Result<Response> {
        self.exchange(NativeFolderSessionCommand::Request {
            attachment_incarnation: attachment_incarnation.into(),
            request: Box::new(request),
        })
        .await
    }
    /// Call only after all ordinary run finalization and owned worker joining.
    /// An unavailable report/ack never changes a committed data-sync outcome.
    pub async fn complete(
        &mut self,
        attachment_incarnation: &str,
        completion: Option<FolderRunCompletion>,
    ) -> Result<()> {
        self.applied(NativeFolderSessionCommand::Complete {
            attachment_incarnation: attachment_incarnation.into(),
            completion,
        })
        .await
    }
    pub async fn retire(&mut self, attachment_incarnation: &str) -> Result<()> {
        self.applied(NativeFolderSessionCommand::Retire {
            attachment_incarnation: attachment_incarnation.into(),
        })
        .await
    }
    pub async fn targets(
        &mut self,
        attachment_incarnation: &str,
    ) -> Result<Vec<NativeFolderPeerTarget>> {
        match self
            .exchange(NativeFolderSessionCommand::Targets {
                attachment_incarnation: attachment_incarnation.into(),
            })
            .await?
        {
            Response::NativeFolderTargets(targets) => Ok(targets),
            _ => {
                self.disconnect();
                Err(Error::Protocol(
                    "unexpected native folder targets response".into(),
                ))
            }
        }
    }
    pub async fn check(
        &mut self,
        attachment_incarnation: &str,
        target: NativeFolderPeerTarget,
    ) -> Result<NativeCompletedCheck> {
        match self
            .exchange(NativeFolderSessionCommand::Check {
                attachment_incarnation: attachment_incarnation.into(),
                target: target.clone(),
            })
            .await?
        {
            Response::NativeFolderCheck(check)
                if check.attachment_incarnation == attachment_incarnation
                    && check.target == target =>
            {
                Ok(check)
            }
            _ => {
                self.disconnect();
                Err(Error::Protocol(
                    "native folder check response identity changed".into(),
                ))
            }
        }
    }
    pub async fn check_with_actions(
        &mut self,
        attachment_incarnation: &str,
        target: NativeFolderPeerTarget,
    ) -> Result<NativeFolderActionCheck> {
        if !self.action_counts {
            return Ok(NativeFolderActionCheck {
                report: self.check(attachment_incarnation, target).await?,
                action_counts: None,
            });
        }
        match self
            .exchange(NativeFolderSessionCommand::CheckWithActions {
                attachment_incarnation: attachment_incarnation.into(),
                target: target.clone(),
            })
            .await?
        {
            Response::NativeFolderActionCheck(check)
                if check.report.attachment_incarnation == attachment_incarnation
                    && check.report.target == target
                    && check.action_counts.is_none_or(|counts| {
                        counts.handled <= counts.planned
                            && matches!(check.report.peer, NativeCompletedPeerState::Running { .. })
                    }) =>
            {
                Ok(check)
            }
            _ => {
                self.disconnect();
                Err(Error::Protocol(
                    "invalid native folder actions response".into(),
                ))
            }
        }
    }
    /// A successful acknowledgement follows destruction of the Provider owner.
    /// A failed/lost acknowledgement remains unknown; Drop still closes locally.
    pub async fn close(mut self) -> Result<()> {
        let result = self.applied(NativeFolderSessionCommand::Close).await;
        self.disconnect();
        result
    }
}

fn require_applied(response: Response) -> Result<()> {
    match response {
        Response::Applied => Ok(()),
        Response::Error { code, message } => Err(Error::Rejected { code, message }),
        _ => Err(Error::Protocol(
            "unexpected native folder session acknowledgement".into(),
        )),
    }
}

pub(crate) async fn serve(
    mut stream: TcpStream,
    mut owner: Box<dyn NativeFolderSessionHandler>,
    io_bytes: Arc<Semaphore>,
    _admission: OwnedSemaphorePermit,
    offer_actions: bool,
) -> Result<()> {
    // Keep owner in this task's stack. Any return, framing error or abort drops
    // it synchronously, including failure to deliver this first acknowledgement.
    let admission = if offer_actions && owner.enable_action_counts() {
        Response::NativeFolderActionsReady
    } else {
        Response::Applied
    };
    write_response(&mut stream, &admission, &io_bytes).await?;
    loop {
        // Idle is deliberate controller lifetime, not a heartbeat lease. Once
        // any frame byte is available the existing bounded framing gets a deadline.
        let mut first = [0];
        if stream.peek(&mut first).await? == 0 {
            return Ok(());
        }
        let (command, permit): (NativeFolderSessionCommand, _) =
            tokio::time::timeout(FRAME_TIMEOUT, read_json_with_budget(&mut stream, &io_bytes))
                .await
                .map_err(|_| Error::Protocol("native folder session frame timed out".into()))??;
        if matches!(command, NativeFolderSessionCommand::Close) {
            drop(permit);
            drop(owner);
            return write_reply(
                &mut stream,
                &NativeFolderSessionReply::retired(Response::Applied),
                &io_bytes,
            )
            .await;
        }
        let reply = tokio::select! {
            response = owner.dispatch(command) => response,
            pending = stream.peek(&mut first) => {
                // A serial client sends no next frame until the reply. Observe
                // EOF independently of a blocked dispatch; reject pipelining.
                return match pending? {
                    0 => Ok(()),
                    _ => Err(Error::Protocol("native folder session request is not serial".into())),
                };
            }
        };
        drop(permit);
        if reply.retired {
            drop(owner);
            return write_reply(&mut stream, &reply, &io_bytes).await;
        }
        write_reply(&mut stream, &reply, &io_bytes).await?;
    }
}

async fn write_response(
    stream: &mut TcpStream,
    response: &Response,
    io_bytes: &Arc<Semaphore>,
) -> Result<()> {
    tokio::time::timeout(
        EXCHANGE_TIMEOUT,
        write_json_with_budget(stream, response, io_bytes),
    )
    .await
    .map_err(|_| Error::Protocol("native folder session response timed out".into()))?
}

async fn write_reply(
    stream: &mut TcpStream,
    reply: &NativeFolderSessionReply,
    io_bytes: &Arc<Semaphore>,
) -> Result<()> {
    tokio::time::timeout(
        EXCHANGE_TIMEOUT,
        write_json_with_budget(stream, reply, io_bytes),
    )
    .await
    .map_err(|_| Error::Protocol("native folder session response timed out".into()))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Handler, Server};
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::{Notify, oneshot};

    #[derive(Default)]
    struct Observed {
        admitted: AtomicUsize,
        retired: AtomicUsize,
        requests: AtomicUsize,
        block: AtomicBool,
        entered: Notify,
        dropped: Notify,
    }
    struct Provider(Arc<Observed>);
    struct Owner(Arc<Observed>);
    impl Drop for Owner {
        fn drop(&mut self) {
            self.0.retired.fetch_add(1, Ordering::SeqCst);
            self.0.dropped.notify_one();
        }
    }
    impl Handler for Provider {
        async fn handle(&self, _app: &str, _request: Request) -> Response {
            Response::Applied
        }
        async fn open_native_folder_session(
            &self,
            app: &str,
            context: NativeFolderSessionContext,
        ) -> Result<Box<dyn NativeFolderSessionHandler>> {
            assert_eq!(app, "owned.native.fixture");
            if context != expected_context() {
                return Err(Error::Protocol("stale context".into()));
            }
            self.0.admitted.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Owner(self.0.clone())))
        }
    }
    impl NativeFolderSessionHandler for Owner {
        fn dispatch(
            &mut self,
            command: NativeFolderSessionCommand,
        ) -> Pin<Box<dyn Future<Output = NativeFolderSessionReply> + Send + '_>> {
            Box::pin(async move {
                if self.0.block.load(Ordering::SeqCst) {
                    self.0.entered.notify_one();
                    return std::future::pending().await;
                }
                match command {
                    NativeFolderSessionCommand::Request { request, .. } => {
                        self.0.requests.fetch_add(1, Ordering::SeqCst);
                        match *request {
                            Request::Ping => NativeFolderSessionReply::continuing(Response::Pong),
                            _ => NativeFolderSessionReply::continuing(Response::Error {
                                code: "fixture_missing".into(),
                                message: "expected fixture probe".into(),
                            }),
                        }
                    }
                    NativeFolderSessionCommand::Begin {
                        attachment_incarnation,
                    } if attachment_incarnation == "stale" => {
                        NativeFolderSessionReply::retired(Response::Error {
                            code: "fixture_stale".into(),
                            message: "stale attachment".into(),
                        })
                    }
                    _ => NativeFolderSessionReply::continuing(Response::Applied),
                }
            })
        }
    }
    fn expected_context() -> NativeFolderSessionContext {
        NativeFolderSessionContext {
            account_public_key: "a".repeat(64),
            provider_instance: "owned-provider".into(),
        }
    }
    struct Fixture {
        _dir: tempfile::TempDir,
        client: Client,
        observed: Arc<Observed>,
        stop: oneshot::Sender<()>,
        task: tokio::task::JoinHandle<Result<()>>,
    }
    impl Fixture {
        async fn start() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("endpoint.json");
            let observed = Arc::new(Observed::default());
            let server = Server::bind(&path, Provider(observed.clone()))
                .await
                .unwrap();
            let (stop, stopped) = oneshot::channel();
            let task = tokio::spawn(server.run_until(async {
                let _ = stopped.await;
            }));
            let client = Client::connect_to("owned.native.fixture", &path)
                .await
                .unwrap()
                .pin_provider_generation()
                .await
                .unwrap();
            Self {
                _dir: dir,
                client,
                observed,
                stop,
                task,
            }
        }
        async fn open(&self) -> NativeFolderSession {
            let context = expected_context();
            self.client
                .open_native_folder_session(context.account_public_key, context.provider_instance)
                .await
                .unwrap()
        }
        async fn finish(self) {
            self.stop.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(3), self.task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
    }
    async fn retired(observed: &Observed, count: usize) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while observed.retired.load(Ordering::SeqCst) < count {
                observed.dropped.notified().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unpinned_and_wrong_context_open_fail_without_owner_and_drop_closes_with_abort_clone() {
        let fixture = Fixture::start().await;
        let unpinned = Client::connect_to(
            "owned.native.fixture",
            fixture._dir.path().join("endpoint.json"),
        )
        .await
        .unwrap();
        let context = expected_context();
        assert!(
            unpinned
                .open_native_folder_session(context.account_public_key, context.provider_instance)
                .await
                .is_err()
        );
        assert!(
            fixture
                .client
                .open_native_folder_session("b".repeat(64), "owned-provider".into())
                .await
                .is_err()
        );
        assert_eq!(fixture.observed.admitted.load(Ordering::SeqCst), 0);
        let session = fixture.open().await;
        let abort = session.abort_handle();
        drop(session);
        assert!(abort.is_closed());
        retired(&fixture.observed, 1).await;
        fixture.finish().await;
    }

    #[tokio::test]
    async fn metadata_client_keeps_original_provider_after_endpoint_file_replacement() {
        let original = Fixture::start().await;
        let replacement = Fixture::start().await;
        let mut session = original.open().await;
        let replacement_bytes = tokio::fs::read(replacement._dir.path().join("endpoint.json"))
            .await
            .unwrap();
        tokio::fs::write(
            original._dir.path().join("endpoint.json"),
            replacement_bytes,
        )
        .await
        .unwrap();
        let metadata = session.metadata_client().await.unwrap();
        assert!(metadata.shares_pinned_provider_generation(&original.client));
        assert!(!metadata.shares_pinned_provider_generation(&replacement.client));
        assert_eq!(
            metadata.request(Request::Ping).await.unwrap(),
            Response::Pong
        );
        session.disconnect();
        assert!(session.metadata_client().await.is_err());
        retired(&original.observed, 1).await;
        original.finish().await;
        replacement.finish().await;
    }

    #[tokio::test]
    async fn retained_idle_survives_ordinary_timeout_and_close_ack_follows_owner_drop() {
        let fixture = Fixture::start().await;
        let context = expected_context();
        // This actual retained handler only acknowledges the old opening shape.
        let mut session = fixture
            .client
            .open_native_folder_session_with_actions(
                context.account_public_key,
                context.provider_instance,
            )
            .await
            .unwrap();
        assert!(!session.action_counts);
        assert!(session.begin_with_actions("one").await.unwrap().is_none());
        assert_eq!(fixture.observed.admitted.load(Ordering::SeqCst), 1);
        session.complete("one", None).await.unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::task::yield_now().await;
        tokio::time::resume();
        assert_eq!(fixture.observed.retired.load(Ordering::SeqCst), 0);
        assert_eq!(
            session.request("one", Request::Ping).await.unwrap(),
            Response::Pong
        );
        session.close().await.unwrap();
        assert_eq!(fixture.observed.retired.load(Ordering::SeqCst), 1);
        fixture.finish().await;
    }

    #[tokio::test]
    async fn expected_data_rejection_preserves_serial_stream_but_stale_admission_retires() {
        let fixture = Fixture::start().await;
        let mut session = fixture.open().await;
        assert!(
            matches!(session.request("one", Request::ListResources).await,
            Err(Error::Rejected { code, .. }) if code == "fixture_missing")
        );
        assert!(!session.is_closed());
        assert_eq!(
            session.request("one", Request::Ping).await.unwrap(),
            Response::Pong
        );
        assert!(session.begin("stale").await.is_err());
        assert!(session.is_closed());
        retired(&fixture.observed, 1).await;
        assert!(session.begin("one").await.is_err());
        assert_eq!(fixture.observed.requests.load(Ordering::SeqCst), 2);
        fixture.finish().await;
    }

    #[tokio::test]
    async fn cancelled_exchange_closes_socket_and_retires_blocked_dispatch_without_replay() {
        let fixture = Fixture::start().await;
        let mut session = fixture.open().await;
        fixture.observed.block.store(true, Ordering::SeqCst);
        {
            let request = session.request("one", Request::Ping);
            tokio::pin!(request);
            tokio::select! {
                _ = fixture.observed.entered.notified() => {},
                result = &mut request => panic!("request unexpectedly returned: {result:?}"),
                _ = tokio::time::sleep(Duration::from_secs(3)) => panic!("dispatch was not entered"),
            }
        }
        assert!(session.is_closed());
        retired(&fixture.observed, 1).await;
        assert!(session.request("one", Request::Ping).await.is_err());
        fixture.finish().await;
    }

    #[tokio::test]
    async fn abort_handle_and_provider_shutdown_retire_original_owners() {
        let fixture = Fixture::start().await;
        let first = fixture.open().await;
        let abort = first.abort_handle();
        abort.abort();
        assert!(first.is_closed());
        retired(&fixture.observed, 1).await;
        let second = fixture.open().await;
        let observed = fixture.observed.clone();
        fixture.finish().await;
        assert_eq!(observed.retired.load(Ordering::SeqCst), 2);
        drop(second);
        drop(first);
        assert!(abort.is_closed());
    }

    #[tokio::test]
    async fn retained_quota_preserves_ordinary_request_capacity_and_releases_after_close() {
        let fixture = Fixture::start().await;
        let mut sessions = Vec::new();
        for _ in 0..MAX_NATIVE_FOLDER_SESSIONS {
            sessions.push(fixture.open().await);
        }
        let context = expected_context();
        assert!(
            matches!(fixture.client.open_native_folder_session(context.account_public_key, context.provider_instance).await,
            Err(Error::Rejected { code, .. }) if code == "native_folder_capacity")
        );
        assert_eq!(
            fixture.client.request(Request::Ping).await.unwrap(),
            Response::Pong
        );
        sessions.pop().unwrap().close().await.unwrap();
        let replacement = fixture.open().await;
        replacement.close().await.unwrap();
        for session in sessions {
            session.close().await.unwrap();
        }
        assert_eq!(
            fixture.observed.admitted.load(Ordering::SeqCst),
            MAX_NATIVE_FOLDER_SESSIONS + 1
        );
        fixture.finish().await;
    }

    #[test]
    fn capability_probe_never_converts_refusal_or_malformed_identity_into_legacy() {
        for kind in [
            std::io::ErrorKind::UnexpectedEof,
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::BrokenPipe,
        ] {
            assert_eq!(
                capability_probe_result(Err(Error::Io(kind.into()))).unwrap(),
                NativeFolderCapability::ReportingUnavailable(
                    NativeFolderCapabilityUnavailable::ResponseUnavailable
                )
            );
        }
        assert_eq!(
            capability_probe_result(Err(Error::Rejected {
                code: NATIVE_FOLDER_UNSUPPORTED_CODE.into(),
                message: String::new()
            }))
            .unwrap(),
            NativeFolderCapability::ReportingUnavailable(
                NativeFolderCapabilityUnavailable::ExplicitUnsupported
            )
        );
        for code in [
            "authentication",
            "permission",
            "native_folder_admission",
            "account_changed",
        ] {
            assert!(matches!(
                capability_probe_result(Err(Error::Rejected {
                    code: code.into(),
                    message: String::new()
                })),
                Err(Error::Rejected { .. })
            ));
        }
        assert!(
            capability_probe_result(Err(Error::Protocol("malformed identity".into()))).is_err()
        );
        assert!(capability_probe_result(Err(Error::NotRunning)).is_err());
        assert_eq!(
            capability_probe_result(Ok(expected_context())).unwrap(),
            NativeFolderCapability::Available(expected_context())
        );
    }

    #[test]
    fn session_frames_cannot_rebind_app_context_or_inject_unknown_fields() {
        assert!(
            serde_json::from_str::<NativeFolderSessionCommand>(
                r#"{"operation":"begin","attachment_incarnation":"one","app_id":"other"}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<NativeFolderSessionContext>(
                r#"{"account_public_key":"a","provider_instance":"p","token":"other"}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<NativeFolderSessionReply>(
                r#"{"response":{"result":"applied"},"retired":false,"owner":"other"}"#
            )
            .is_err()
        );
    }
}
