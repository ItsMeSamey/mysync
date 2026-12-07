//! An optional local lifetime lease for one positively admitted terminal forward.
//!
//! The lease has no stdin role. Its disposal requests exact-session cancellation;
//! only a successful Provider close response confirms cleanup. Keep framing
//! futures owned through completion, or permanently close the lease on cancellation.

use crate::host_control::{
    MAX_CONTROL_ERROR_BYTES, MAX_SESSION_ID_BYTES, read_bounded_json_frame,
    write_bounded_json_frame,
};
use crate::protocol::{LocalForwardRecord, PreparedLocalForward, Target};
use crate::{Client, Error, Result};
use serde::{Deserialize, Serialize};
use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

pub const MAX_FORWARD_LEASE_FRAME_BYTES: usize = 16 * 1024;
pub const MAX_FORWARD_ADMISSION_MS: u32 = 20_000;
const MAX_LEASE_ERROR_CODE_BYTES: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ForwardLeaseMessage {
    Ready {
        generation: String,
        forward: LocalForwardRecord,
    },
    Failed {
        code: String,
        message: String,
    },
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn valid_identity(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_SESSION_ID_BYTES
}

impl ForwardLeaseMessage {
    fn validate(&self) -> io::Result<()> {
        match self {
            Self::Ready {
                generation,
                forward,
            } => {
                if !valid_identity(generation)
                    || !valid_identity(&forward.id)
                    || !valid_identity(&forward.session_id)
                    || !crate::protocol::validate_resource_id(&forward.tunnel_id)
                    || !forward.stream_control_v1
                    || forward.port == 0
                    || !forward
                        .host
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|address| address.is_loopback())
                {
                    return Err(invalid("invalid controlled forward admission"));
                }
            }
            Self::Failed { code, message } => {
                if code.is_empty()
                    || code.len() > MAX_LEASE_ERROR_CODE_BYTES
                    || message.len() > MAX_CONTROL_ERROR_BYTES
                {
                    return Err(invalid("forward admission error exceeds its bound"));
                }
            }
        }
        Ok(())
    }
}

/// EOF between messages is clean; a partial prefix or body is an error.
/// Cancel this read only when permanently closing the lease.
pub async fn read_forward_lease_message<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> io::Result<Option<ForwardLeaseMessage>> {
    let message: Option<ForwardLeaseMessage> =
        read_bounded_json_frame(reader, MAX_FORWARD_LEASE_FRAME_BYTES).await?;
    if let Some(message) = &message {
        message.validate()?;
    }
    Ok(message)
}

/// Validate before writing. Cancel only when permanently closing the lease.
pub async fn write_forward_lease_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &ForwardLeaseMessage,
) -> io::Result<()> {
    message.validate()?;
    write_bounded_json_frame(writer, message, MAX_FORWARD_LEASE_FRAME_BYTES).await
}

/// Owns a local session lifetime independently of the raw data socket's half-close.
/// Dropping this value closes the lease and requests cancellation; it does not
/// establish that the remote host has finished cleanup.
pub struct OwnedLocalForward {
    record: LocalForwardRecord,
    provider: Client,
    lease: Mutex<Option<TcpStream>>,
    close_confirmed: AtomicBool,
}

// Do not hold the mutex across Provider I/O. Every polled close owns a guard,
// so completion or cancellation of any concurrent close releases the lease.
struct CloseLeaseOnDrop<'a>(&'a Mutex<Option<TcpStream>>);

impl Drop for CloseLeaseOnDrop<'_> {
    fn drop(&mut self) {
        let socket = match self.0.lock() {
            Ok(mut lease) => lease.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        drop(socket);
    }
}

impl std::fmt::Debug for OwnedLocalForward {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OwnedLocalForward")
            .field("record", &self.record)
            .field(
                "close_confirmed",
                &self.close_confirmed.load(Ordering::Acquire),
            )
            .finish_non_exhaustive()
    }
}

impl OwnedLocalForward {
    pub(crate) async fn attach(
        provider: Client,
        prepared: PreparedLocalForward,
        target: Target,
        tunnel_id: &str,
    ) -> Result<Self> {
        let admission = async {
            if !valid_identity(&prepared.forward_id)
                || !valid_identity(&prepared.session_id)
                || !valid_identity(&prepared.generation)
                || prepared.lease.port == 0
                || prepared.admission_timeout_ms == 0
                || prepared.admission_timeout_ms > MAX_FORWARD_ADMISSION_MS
            {
                return Err(Error::Protocol("invalid prepared forward admission".into()));
            }
            let mut lease = TcpStream::connect(("127.0.0.1", prepared.lease.port)).await?;
            lease.set_nodelay(true)?;
            // This token authenticates only this lease; it is not a host-control capability.
            lease
                .write_all(prepared.lease.capability.as_bytes())
                .await?;
            match read_forward_lease_message(&mut lease).await? {
                Some(ForwardLeaseMessage::Ready {
                    generation,
                    forward,
                }) => {
                    if generation != prepared.generation
                        || forward.id != prepared.forward_id
                        || forward.session_id != prepared.session_id
                        || forward.target != target
                        || forward.tunnel_id != tunnel_id
                    {
                        return Err(Error::Protocol("forward admission identity changed".into()));
                    }
                    Ok((forward, lease))
                }
                Some(ForwardLeaseMessage::Failed { code, message }) => {
                    Err(Error::Rejected { code, message })
                }
                None => Err(Error::Protocol(
                    "Provider closed before forward admission".into(),
                )),
            }
        };
        // The Provider enforces its original reservation deadline. This bound is
        // only its advertised remaining admission budget, never a command timer.
        let duration = Duration::from_millis(u64::from(
            prepared.admission_timeout_ms.min(MAX_FORWARD_ADMISSION_MS),
        ));
        let admitted = match tokio::time::timeout(duration, admission).await {
            Ok(result) => result,
            Err(_) => Err(Error::Protocol(
                "controlled forward admission timed out".into(),
            )),
        };
        match admitted {
            Ok((record, lease)) => Ok(Self {
                record,
                provider,
                lease: Mutex::new(Some(lease)),
                close_confirmed: AtomicBool::new(false),
            }),
            Err(source) => match provider.close_local_forward(&prepared.forward_id).await {
                Ok(()) => Err(source),
                Err(Error::Rejected { ref code, .. }) if code == "not_found" => Err(source),
                Err(cleanup) => Err(Error::ForwardAdmissionCleanup {
                    source: Box::new(source),
                    cleanup: Box::new(cleanup),
                }),
            },
        }
    }

    pub fn record(&self) -> &LocalForwardRecord {
        &self.record
    }

    /// Ask the same Provider generation to settle this exact session, then close
    /// the local lease even when cleanup could not be confirmed. Unknown/not_found
    /// is an error; only an earlier successful response makes repeated close a no-op.
    /// Cancelling this future after it is polled also closes the local lease, but
    /// does not confirm remote cleanup. The pinned Provider remains available for retry.
    pub async fn close(&self) -> Result<()> {
        if self.close_confirmed.load(Ordering::Acquire) {
            return Ok(());
        }
        let lease = CloseLeaseOnDrop(&self.lease);
        let result = self.provider.close_local_forward(&self.record.id).await;
        drop(lease);
        if result.is_ok() {
            self.close_confirmed.store(true, Ordering::Release);
        }
        // Another already-running close may have confirmed cleanup while this
        // request was awaiting a now-retired settlement record.
        if self.close_confirmed.load(Ordering::Acquire) {
            Ok(())
        } else {
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_control::{ControlCapability, HostEndpoint};
    use crate::protocol::{Request, Response};
    use std::future::Future;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use tokio::sync::{Notify, oneshot};

    const TEST_LIMIT: Duration = Duration::from_secs(5);

    enum CloseBehavior {
        Immediate(Option<&'static str>),
        StallFirst {
            first_started: Arc<Notify>,
            release_first: Arc<Notify>,
            retry_error: Option<&'static str>,
        },
        ConfirmThenForget {
            second_started: Arc<Notify>,
            release_second: Arc<Notify>,
        },
    }

    struct ProviderFixture {
        closes: Arc<AtomicUsize>,
        behavior: CloseBehavior,
    }
    impl crate::Handler for ProviderFixture {
        async fn handle(&self, _: &str, request: Request) -> Response {
            match request {
                Request::Ping => Response::Pong,
                Request::CloseLocalForward { forward_id } => {
                    assert_eq!(forward_id, "owned-forward");
                    let index = self.closes.fetch_add(1, Ordering::AcqRel);
                    let error = match &self.behavior {
                        CloseBehavior::Immediate(code) => *code,
                        CloseBehavior::StallFirst {
                            first_started,
                            release_first,
                            retry_error,
                        } => {
                            if index == 0 {
                                first_started.notify_one();
                                release_first.notified().await;
                                None
                            } else {
                                *retry_error
                            }
                        }
                        CloseBehavior::ConfirmThenForget {
                            second_started,
                            release_second,
                        } => {
                            if index == 0 {
                                second_started.notified().await;
                                None
                            } else {
                                second_started.notify_one();
                                release_second.notified().await;
                                Some("not_found")
                            }
                        }
                    };
                    match error {
                        None => Response::Applied,
                        Some(code) => Response::Error {
                            code: code.into(),
                            message: "fixture cleanup was not confirmed".into(),
                        },
                    }
                }
                _ => Response::Error {
                    code: "unsupported".into(),
                    message: "unexpected fixture request".into(),
                },
            }
        }
    }

    // Observe the scenario's panic/timeout before stopping and joining its private
    // Provider, so a failed assertion cannot leave an authenticated handler alive.
    async fn with_provider<F, Fut>(behavior: CloseBehavior, scenario: F)
    where
        F: FnOnce(Client, Arc<AtomicUsize>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("endpoint.json");
        let closes = Arc::new(AtomicUsize::new(0));
        let server = crate::Server::bind(
            &path,
            ProviderFixture {
                closes: Arc::clone(&closes),
                behavior,
            },
        )
        .await
        .unwrap();
        let endpoint: crate::Endpoint =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let (stop, stopped) = oneshot::channel();
        let mut serving = tokio::spawn(server.run_until(async {
            let _ = stopped.await;
        }));
        let mut exercise = tokio::spawn(async move {
            let provider = Client::connect_to_endpoint("owned.lease", endpoint)
                .await
                .unwrap();
            scenario(provider, closes).await;
        });
        let outcome = match tokio::time::timeout(TEST_LIMIT, &mut exercise).await {
            Ok(result) => Some(result),
            Err(_) => {
                exercise.abort();
                let _ = exercise.await;
                None
            }
        };
        let _ = stop.send(());
        let settlement = match tokio::time::timeout(TEST_LIMIT, &mut serving).await {
            Ok(result) => Some(result),
            Err(_) => {
                serving.abort();
                let _ = serving.await;
                None
            }
        };
        settlement
            .expect("fixture Provider cleanup timed out")
            .unwrap()
            .unwrap();
        outcome.expect("lease scenario timed out").unwrap();
    }

    fn forward(port: u16) -> LocalForwardRecord {
        LocalForwardRecord {
            stream_control_v1: true,
            id: "owned-forward".into(),
            session_id: "owned-session".into(),
            target: Target::device("owned-device"),
            tunnel_id: "owned-shell".into(),
            host: "127.0.0.1".into(),
            port,
        }
    }
    fn prepared(port: u16) -> PreparedLocalForward {
        PreparedLocalForward {
            forward_id: "owned-forward".into(),
            session_id: "owned-session".into(),
            generation: "owned-generation".into(),
            lease: HostEndpoint {
                port,
                capability: ControlCapability::from_hex(&"d6".repeat(32)).unwrap(),
            },
            admission_timeout_ms: 20_000,
        }
    }
    async fn accept_lease(listener: TcpListener, message: ForwardLeaseMessage) -> TcpStream {
        let (mut lease, _) = listener.accept().await.unwrap();
        let mut token = [0; 32];
        lease.read_exact(&mut token).await.unwrap();
        assert_eq!(token, [0xd6; 32]);
        write_forward_lease_message(&mut lease, &message)
            .await
            .unwrap();
        lease
    }
    async fn observe_eof(lease: &mut TcpStream) {
        let mut byte = [0];
        assert_eq!(lease.read(&mut byte).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn forward_lease_frames_survive_fragmentation_and_resource_length_boundary() {
        let mut record = forward(12345);
        record.tunnel_id = "x".repeat(1024);
        let frames = vec![
            ForwardLeaseMessage::Ready {
                generation: "owned-generation".into(),
                forward: record,
            },
            ForwardLeaseMessage::Failed {
                code: "cleanup_pending".into(),
                message: "Waiting for the owned host".into(),
            },
        ];
        let (mut writer, mut reader) = tokio::io::duplex(7);
        let expected = frames.clone();
        tokio::time::timeout(TEST_LIMIT, async {
            let send = async {
                for frame in frames {
                    write_forward_lease_message(&mut writer, &frame)
                        .await
                        .unwrap();
                }
                writer.shutdown().await.unwrap();
            };
            let receive = async {
                for frame in expected {
                    assert_eq!(
                        read_forward_lease_message(&mut reader).await.unwrap(),
                        Some(frame)
                    );
                }
                assert_eq!(read_forward_lease_message(&mut reader).await.unwrap(), None);
            };
            tokio::join!(send, receive);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn forward_lease_rejects_partial_oversized_and_invalid_ready_frames() {
        let mut partial: &[u8] = &[0, 0, 0, 20, b'{'];
        assert_eq!(
            read_forward_lease_message(&mut partial)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        let prefix = ((MAX_FORWARD_LEASE_FRAME_BYTES + 1) as u32).to_be_bytes();
        let mut oversized = prefix.as_slice();
        assert_eq!(
            read_forward_lease_message(&mut oversized)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let mut record = forward(12345);
        record.stream_control_v1 = false;
        let mut output = Vec::new();
        assert!(
            write_forward_lease_message(
                &mut output,
                &ForwardLeaseMessage::Ready {
                    generation: "owned-generation".into(),
                    forward: record
                }
            )
            .await
            .is_err()
        );
        assert!(output.is_empty());
    }

    #[tokio::test]
    async fn stdin_half_close_keeps_lease_alive_until_output_drains_and_owner_drops() {
        with_provider(
            CloseBehavior::Immediate(None),
            |provider, closes| async move {
                let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
                let data_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
                let preparation = prepared(listener.local_addr().unwrap().port());
                let record = forward(data_listener.local_addr().unwrap().port());
                let data_port = record.port;
                let server = async move {
                    let mut lease = accept_lease(
                        listener,
                        ForwardLeaseMessage::Ready {
                            generation: "owned-generation".into(),
                            forward: record,
                        },
                    )
                    .await;
                    let (mut data, _) = data_listener.accept().await.unwrap();
                    let mut input = Vec::new();
                    data.read_to_end(&mut input).await.unwrap();
                    assert_eq!(input, b"owned input");
                    let mut byte = [0];
                    assert_eq!(
                        lease.try_read(&mut byte).unwrap_err().kind(),
                        io::ErrorKind::WouldBlock
                    );
                    data.write_all(&vec![0x6a; 48 * 1024]).await.unwrap();
                    data.shutdown().await.unwrap();
                    observe_eof(&mut lease).await;
                };
                let client = async move {
                    let owner = OwnedLocalForward::attach(
                        provider,
                        preparation,
                        Target::device("owned-device"),
                        "owned-shell",
                    )
                    .await
                    .unwrap();
                    let data = TcpStream::connect(("127.0.0.1", data_port)).await.unwrap();
                    let (mut read, mut write) = data.into_split();
                    write.write_all(b"owned input").await.unwrap();
                    write.shutdown().await.unwrap();
                    let mut tail = Vec::new();
                    read.read_to_end(&mut tail).await.unwrap();
                    assert_eq!(tail, vec![0x6a; 48 * 1024]);
                    assert_eq!(owner.record().id, "owned-forward");
                    drop(owner);
                };
                tokio::join!(server, client);
                assert_eq!(closes.load(Ordering::Acquire), 0); // Drop requests lease cancellation, not RPC confirmation.
            },
        )
        .await;
    }

    #[tokio::test]
    async fn close_preserves_unknown_cleanup_and_caches_only_confirmed_settlement() {
        for code in [None, Some("not_found")] {
            with_provider(
                CloseBehavior::Immediate(code),
                move |provider, closes| async move {
                    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
                    let preparation = prepared(listener.local_addr().unwrap().port());
                    let (closed, observed) = oneshot::channel();
                    let server = async move {
                        let mut lease = accept_lease(
                            listener,
                            ForwardLeaseMessage::Ready {
                                generation: "owned-generation".into(),
                                forward: forward(12345),
                            },
                        )
                        .await;
                        observe_eof(&mut lease).await;
                        let _ = closed.send(());
                    };
                    let client = async move {
                        let owner = OwnedLocalForward::attach(
                            provider,
                            preparation,
                            Target::device("owned-device"),
                            "owned-shell",
                        )
                        .await
                        .unwrap();
                        for _ in 0..2 {
                            match (code, owner.close().await) {
                                (None, Ok(())) => {}
                                (Some("not_found"), Err(Error::Rejected { code, .. })) => {
                                    assert_eq!(code, "not_found")
                                }
                                (_, result) => panic!("wrong close result: {result:?}"),
                            }
                        }
                        observed.await.unwrap(); // The lease closes even while the failed owner remains alive.
                        assert_eq!(owner.record().session_id, "owned-session");
                    };
                    tokio::join!(server, client);
                    assert_eq!(
                        closes.load(Ordering::Acquire),
                        if code.is_none() { 1 } else { 2 }
                    );
                },
            )
            .await;
        }
    }

    #[tokio::test]
    async fn cancelling_close_releases_lease_without_confirming_cleanup_and_allows_retry() {
        for retry_error in [None, Some("not_found")] {
            let first_started = Arc::new(Notify::new());
            let release_first = Arc::new(Notify::new());
            with_provider(
                CloseBehavior::StallFirst {
                    first_started: Arc::clone(&first_started),
                    release_first: Arc::clone(&release_first),
                    retry_error,
                },
                move |provider, closes| async move {
                    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
                    let preparation = prepared(listener.local_addr().unwrap().port());
                    let (owner, mut lease) = tokio::join!(
                        OwnedLocalForward::attach(
                            provider,
                            preparation,
                            Target::device("owned-device"),
                            "owned-shell",
                        ),
                        accept_lease(
                            listener,
                            ForwardLeaseMessage::Ready {
                                generation: "owned-generation".into(),
                                forward: forward(12345),
                            },
                        ),
                    );
                    let owner = Arc::new(owner.unwrap());
                    let mut closing = Box::pin(owner.close());
                    tokio::select! {
                        result = &mut closing => panic!("close returned before release: {result:?}"),
                        _ = first_started.notified() => {}
                    }
                    assert_eq!(closes.load(Ordering::Acquire), 1);
                    let mut byte = [0];
                    assert_eq!(
                        lease.try_read(&mut byte).unwrap_err().kind(),
                        io::ErrorKind::WouldBlock,
                    );
                    // A timeout drops this same owned future. Keep the owner alive
                    // so its eventual Drop cannot falsely satisfy the EOF oracle.
                    drop(closing);
                    let eof = tokio::time::timeout(TEST_LIMIT / 2, observe_eof(&mut lease)).await;
                    release_first.notify_one();
                    eof.expect("cancelled close retained the live lease");
                    assert!(!owner.close_confirmed.load(Ordering::Acquire));
                    assert_eq!(owner.record().session_id, "owned-session");
                    for _ in 0..2 {
                        match (retry_error, owner.close().await) {
                            (None, Ok(())) => {}
                            (Some("not_found"), Err(Error::Rejected { code, .. })) => {
                                assert_eq!(code, "not_found");
                            }
                            (_, result) => panic!("wrong retry result: {result:?}"),
                        }
                    }
                    assert_eq!(
                        owner.close_confirmed.load(Ordering::Acquire),
                        retry_error.is_none(),
                    );
                    assert_eq!(
                        closes.load(Ordering::Acquire),
                        if retry_error.is_none() { 2 } else { 3 },
                    );
                },
            )
            .await;
        }
    }

    #[tokio::test]
    async fn concurrent_close_keeps_known_confirmation_after_the_record_retires() {
        let second_started = Arc::new(Notify::new());
        let release_second = Arc::new(Notify::new());
        with_provider(
            CloseBehavior::ConfirmThenForget {
                second_started,
                release_second: Arc::clone(&release_second),
            },
            move |provider, closes| async move {
                let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
                let preparation = prepared(listener.local_addr().unwrap().port());
                let server = async move {
                    let mut lease = accept_lease(
                        listener,
                        ForwardLeaseMessage::Ready {
                            generation: "owned-generation".into(),
                            forward: forward(12345),
                        },
                    )
                    .await;
                    observe_eof(&mut lease).await;
                };
                let client = async move {
                    let owner = OwnedLocalForward::attach(
                        provider,
                        preparation,
                        Target::device("owned-device"),
                        "owned-shell",
                    )
                    .await
                    .unwrap();
                    let close = || async {
                        let result = owner.close().await;
                        if result.is_ok() {
                            release_second.notify_one();
                        }
                        result
                    };
                    let (first, second) = tokio::join!(close(), close());
                    first.unwrap();
                    second.unwrap();
                    owner.close().await.unwrap();
                };
                tokio::join!(server, client);
                assert_eq!(closes.load(Ordering::Acquire), 2);
            },
        )
        .await;
    }

    #[tokio::test]
    async fn mismatched_ready_releases_exact_preparation_and_preserves_both_failures() {
        for cleanup_code in [None, Some("cleanup_pending")] {
            with_provider(CloseBehavior::Immediate(cleanup_code), move |provider, closes| async move {
                let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
                let preparation = prepared(listener.local_addr().unwrap().port());
                let server = async move {
                    let mut lease = accept_lease(listener, ForwardLeaseMessage::Ready { generation: "different-generation".into(), forward: forward(12345) }).await;
                    observe_eof(&mut lease).await;
                };
                let client = async move {
                    let error = OwnedLocalForward::attach(provider, preparation, Target::device("owned-device"), "owned-shell").await.unwrap_err();
                    match (cleanup_code, error) {
                        (None, Error::Protocol(message)) => assert!(message.contains("identity changed")),
                        (Some("cleanup_pending"), Error::ForwardAdmissionCleanup { source, cleanup }) => {
                            assert!(matches!(*source, Error::Protocol(ref message) if message.contains("identity changed")));
                            assert!(matches!(*cleanup, Error::Rejected { ref code, .. } if code == "cleanup_pending"));
                        }
                        (_, error) => panic!("wrong admission failure: {error:?}"),
                    }
                };
                tokio::join!(server, client);
                assert_eq!(closes.load(Ordering::Acquire), 1);
            }).await;
        }
    }

    #[tokio::test]
    async fn cancelling_attach_before_ready_permanently_closes_its_authenticated_lease() {
        with_provider(
            CloseBehavior::Immediate(None),
            |provider, closes| async move {
                let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
                let preparation = prepared(listener.local_addr().unwrap().port());
                let (attached, attachment_observed) = oneshot::channel();
                let server = async move {
                    let (mut lease, _) = listener.accept().await.unwrap();
                    let mut token = [0; 32];
                    lease.read_exact(&mut token).await.unwrap();
                    assert_eq!(token, [0xd6; 32]);
                    let _ = attached.send(());
                    observe_eof(&mut lease).await;
                };
                let client = async move {
                    let mut admission = Box::pin(OwnedLocalForward::attach(
                        provider,
                        preparation,
                        Target::device("owned-device"),
                        "owned-shell",
                    ));
                    tokio::select! {
                        result = &mut admission => panic!("admitted before Ready: {result:?}"),
                        result = attachment_observed => result.unwrap(),
                    }
                    drop(admission); // Drop the owned future, not only a Pin<&mut _>.
                };
                tokio::join!(server, client);
                assert_eq!(closes.load(Ordering::Acquire), 0);
            },
        )
        .await;
    }
}
