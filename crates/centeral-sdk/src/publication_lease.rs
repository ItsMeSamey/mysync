//! Owned local lifetime for one exclusive controlled-tunnel publication.
//!
//! The one-use lease admits an immutable registration and remains open for the
//! lifetime of its host. Disposal requests retirement; only a successful close
//! response confirms that the Provider joined its publication worker.

use crate::host_control::{
    ControlCapability, MAX_CONTROL_ERROR_BYTES, MAX_SESSION_ID_BYTES, read_bounded_json_frame,
    write_bounded_json_frame,
};
use crate::protocol::{
    PreparedTunnelPublication, TunnelEndpointProtocol, TunnelRecord, TunnelRetirement,
    TunnelTransport,
};
use crate::{Client, Error, Result};
use serde::{Deserialize, Serialize};
use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

pub const MAX_PUBLICATION_LEASE_FRAME_BYTES: usize = 16 * 1024;
pub const MAX_PUBLICATION_ADMISSION_MS: u32 = 20_000;
const MAX_LEASE_ERROR_CODE_BYTES: usize = 128;

/// Admission confirms the reserved generation and tunnel, without copying an
/// unbounded ACL into the bounded lifetime channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PublicationLeaseMessage {
    Ready {
        generation: String,
        tunnel_id: String,
    },
    Failed {
        code: String,
        message: String,
    },
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn valid_generation(generation: &str) -> bool {
    !generation.is_empty() && generation.len() <= MAX_SESSION_ID_BYTES
}

impl PublicationLeaseMessage {
    fn validate(&self) -> io::Result<()> {
        match self {
            Self::Ready {
                generation,
                tunnel_id,
            } => {
                if !valid_generation(generation)
                    || !crate::protocol::validate_resource_id(tunnel_id)
                {
                    return Err(invalid("invalid controlled publication admission"));
                }
            }
            Self::Failed { code, message } => {
                if code.is_empty()
                    || code.len() > MAX_LEASE_ERROR_CODE_BYTES
                    || message.len() > MAX_CONTROL_ERROR_BYTES
                {
                    return Err(invalid("publication admission error exceeds its bound"));
                }
            }
        }
        Ok(())
    }
}

/// EOF between messages is clean; a partial prefix or body is an error.
/// Cancel this read only when permanently closing the lease.
pub async fn read_publication_lease_message<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> io::Result<Option<PublicationLeaseMessage>> {
    let message: Option<PublicationLeaseMessage> =
        read_bounded_json_frame(reader, MAX_PUBLICATION_LEASE_FRAME_BYTES).await?;
    if let Some(message) = &message {
        message.validate()?;
    }
    Ok(message)
}

/// Validate before writing. Cancel only when permanently closing the lease.
pub async fn write_publication_lease_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &PublicationLeaseMessage,
) -> io::Result<()> {
    message.validate()?;
    write_bounded_json_frame(writer, message, MAX_PUBLICATION_LEASE_FRAME_BYTES).await
}

/// Owns a live controlled publication independently of the host-control listener.
/// Dropping this value closes the local lease and requests exact-generation
/// retirement. Drop does not establish that Provider cleanup has completed.
pub struct OwnedTunnelPublication {
    record: TunnelRecord,
    generation: String,
    control_capability: ControlCapability,
    provider: Client,
    lease: Mutex<Option<TcpStream>>,
    close_gate: tokio::sync::Mutex<()>,
    confirmed_retirement: Mutex<Option<TunnelRetirement>>,
    close_confirmed: AtomicBool,
}

impl std::fmt::Debug for OwnedTunnelPublication {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OwnedTunnelPublication")
            .field("tunnel_id", &self.record.id)
            .field("generation", &self.generation)
            .field("is_closed", &self.is_closed())
            .field(
                "close_confirmed",
                &self.close_confirmed.load(Ordering::Acquire),
            )
            .finish_non_exhaustive()
    }
}

// Construct this before close's first await. Cancellation must permanently close
// the lease too, including while a concurrent retirement is being serialized.
struct DropLeaseOnReturn<'a>(&'a Mutex<Option<TcpStream>>);

impl Drop for DropLeaseOnReturn<'_> {
    fn drop(&mut self) {
        let mut lease = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Keep the lock until the socket is destroyed: is_closed cannot report
        // closure merely because another stack frame temporarily owns the socket.
        drop(lease.take());
    }
}

impl OwnedTunnelPublication {
    pub(crate) async fn attach(
        provider: Client,
        prepared: PreparedTunnelPublication,
        control_capability: ControlCapability,
    ) -> Result<Self> {
        if !valid_generation(&prepared.generation)
            || !crate::protocol::validate_resource_id(&prepared.tunnel.id)
            || prepared.tunnel.owner_app != provider.app_id()
            || prepared.tunnel.endpoint_protocol != TunnelEndpointProtocol::ControlledStreamV1
            || prepared.tunnel.transport != TunnelTransport::Tcp
            || prepared.tunnel.host != "127.0.0.1"
            || prepared.tunnel.port == 0
            || prepared.lease.port == 0
            || prepared.admission_timeout_ms == 0
            || prepared.admission_timeout_ms > MAX_PUBLICATION_ADMISSION_MS
        {
            return Err(Error::Protocol(
                "invalid prepared publication admission".into(),
            ));
        }
        let admission = async {
            let mut lease = TcpStream::connect(("127.0.0.1", prepared.lease.port)).await?;
            lease.set_nodelay(true)?;
            // This authenticates only the one-use lease, not host-control traffic.
            lease
                .write_all(prepared.lease.capability.as_bytes())
                .await?;
            match read_publication_lease_message(&mut lease).await? {
                Some(PublicationLeaseMessage::Ready {
                    generation,
                    tunnel_id,
                }) => {
                    if generation != prepared.generation || tunnel_id != prepared.tunnel.id {
                        return Err(Error::Protocol(
                            "publication admission identity changed".into(),
                        ));
                    }
                    Ok(lease)
                }
                Some(PublicationLeaseMessage::Failed { code, message }) => {
                    Err(Error::Rejected { code, message })
                }
                None => Err(Error::Protocol(
                    "Provider closed before publication admission".into(),
                )),
            }
        };
        // The Provider independently enforces the original reservation deadline.
        // An interrupted attach closes its local socket; an unattached reservation
        // expires without publishing. Never retire an unconfirmed owner by ID alone.
        let lease = tokio::time::timeout(
            Duration::from_millis(u64::from(prepared.admission_timeout_ms)),
            admission,
        )
        .await
        .map_err(|_| Error::Protocol("controlled publication admission timed out".into()))??;
        Ok(Self {
            record: prepared.tunnel,
            generation: prepared.generation,
            control_capability,
            provider,
            lease: Mutex::new(Some(lease)),
            close_gate: tokio::sync::Mutex::new(()),
            confirmed_retirement: Mutex::new(None),
            close_confirmed: AtomicBool::new(false),
        })
    }

    /// Registration identity captured when this lease was prepared. Its `allowed`
    /// list is intentionally empty; query the Provider's ordinary tunnel catalog
    /// for current grants. Claiming a publication never clears existing grants.
    pub fn record(&self) -> &TunnelRecord {
        &self.record
    }

    pub fn generation(&self) -> &str {
        &self.generation
    }

    /// Whether the local lease socket has actually been destroyed. This does not
    /// imply that the Provider confirmed retirement or that its worker has joined.
    pub fn is_closed(&self) -> bool {
        self.lease
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_none()
    }

    /// Retire this exact lease generation using the original Provider generation.
    /// The local socket closes on success, error, or cancellation of this future.
    /// Provider retirement must cancel and join its own worker independently of
    /// client EOF before replying. A successful repeat confirms only the same
    /// metadata write or no requested write. A new metadata write after confirmed
    /// retirement is rejected. A failed close may be retried against the same generation.
    pub async fn close(&self, retirement: Option<TunnelRetirement>) -> Result<()> {
        let close_local = DropLeaseOnReturn(&self.lease);
        let _gate = self.close_gate.lock().await;
        if self.close_confirmed.load(Ordering::Acquire) {
            let confirmed = self
                .confirmed_retirement
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if retirement.is_none() || *confirmed == retirement {
                return Ok(());
            }
            return Err(Error::Rejected {
                code: "publication_retirement_unconfirmed".into(),
                message: "The publication is retired; this metadata write was not confirmed".into(),
            });
        }
        let result = self
            .provider
            .retire_tunnel_publication(
                &self.record.id,
                self.control_capability.clone(),
                &self.generation,
                retirement.clone(),
            )
            .await;
        if result.is_ok() {
            *self
                .confirmed_retirement
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = retirement;
            self.close_confirmed.store(true, Ordering::Release);
        }
        drop(close_local);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_control::HostEndpoint;
    use crate::protocol::{Request, Response, Target};
    use std::future::Future;
    use std::sync::Arc;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use tokio::sync::{Notify, oneshot};

    const TEST_LIMIT: Duration = Duration::from_secs(5);

    #[derive(Clone)]
    enum RetireBehavior {
        Immediate(Option<&'static str>),
        Delayed {
            started: Arc<Notify>,
            release: Arc<Notify>,
        },
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Retirement {
        tunnel_id: String,
        control_capability: ControlCapability,
        generation: String,
        retirement: Option<TunnelRetirement>,
    }

    struct ProviderFixture {
        requests: Arc<Mutex<Vec<Retirement>>>,
        behavior: RetireBehavior,
    }

    impl crate::Handler for ProviderFixture {
        async fn handle(&self, _app_id: &str, request: Request) -> Response {
            match request {
                Request::RetireTunnelPublication {
                    tunnel_id,
                    control_capability,
                    generation,
                    retirement,
                } => {
                    self.requests.lock().unwrap().push(Retirement {
                        tunnel_id,
                        control_capability,
                        generation,
                        retirement,
                    });
                    let error = match &self.behavior {
                        RetireBehavior::Immediate(error) => *error,
                        RetireBehavior::Delayed { started, release } => {
                            started.notify_one();
                            release.notified().await;
                            None
                        }
                    };
                    match error {
                        None => Response::Applied,
                        Some(code) => Response::Error {
                            code: code.into(),
                            message: "fixture retirement was not confirmed".into(),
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

    // Scenarios own their lease futures directly. Join their outcome before
    // stopping and joining the only spawned Provider, including panic/timeout.
    async fn with_provider<F, Fut>(behavior: RetireBehavior, scenario: F)
    where
        F: FnOnce(Client, Arc<Mutex<Vec<Retirement>>>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("endpoint.json");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server = crate::Server::bind(
            &path,
            ProviderFixture {
                requests: Arc::clone(&requests),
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
            let provider = Client::connect_to_endpoint("owned.publication", endpoint)
                .await
                .unwrap();
            scenario(provider, requests).await;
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
        outcome.expect("publication scenario timed out").unwrap();
    }

    fn control_capability() -> ControlCapability {
        ControlCapability::from_hex(&"c5".repeat(32)).unwrap()
    }

    fn prepared(lease_port: u16) -> PreparedTunnelPublication {
        PreparedTunnelPublication {
            generation: "publication-generation".into(),
            lease: HostEndpoint {
                port: lease_port,
                capability: ControlCapability::from_hex(&"e7".repeat(32)).unwrap(),
            },
            admission_timeout_ms: MAX_PUBLICATION_ADMISSION_MS,
            tunnel: TunnelRecord {
                endpoint_protocol: TunnelEndpointProtocol::ControlledStreamV1,
                owner_app: "owned.publication".into(),
                id: "owned-shell".into(),
                display_name: "Owned shell".into(),
                transport: TunnelTransport::Tcp,
                host: "127.0.0.1".into(),
                port: 23456,
                allowed: Vec::new(),
            },
        }
    }

    fn ready() -> PublicationLeaseMessage {
        PublicationLeaseMessage::Ready {
            generation: "publication-generation".into(),
            tunnel_id: "owned-shell".into(),
        }
    }

    async fn accept_lease(listener: TcpListener) -> TcpStream {
        let (mut lease, _) = listener.accept().await.unwrap();
        let mut token = [0; 32];
        lease.read_exact(&mut token).await.unwrap();
        assert_eq!(token, [0xe7; 32]);
        lease
    }

    async fn observe_eof(lease: &mut TcpStream) {
        let mut byte = [0];
        assert_eq!(lease.read(&mut byte).await.unwrap(), 0);
    }

    async fn admitted(provider: Client) -> (OwnedTunnelPublication, TcpStream) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let preparation = prepared(listener.local_addr().unwrap().port());
        let server = async {
            let mut lease = accept_lease(listener).await;
            write_publication_lease_message(&mut lease, &ready())
                .await
                .unwrap();
            lease
        };
        let client = OwnedTunnelPublication::attach(provider, preparation, control_capability());
        let (lease, owner) = tokio::join!(server, client);
        (owner.unwrap(), lease)
    }

    #[tokio::test]
    async fn publication_frames_survive_fragmentation_without_encoding_the_acl() {
        let mut preparation = prepared(23457);
        preparation.tunnel.allowed = (0..2_000)
            .map(|index| Target::device(format!("owned-device-{index}")))
            .collect();
        assert!(serde_json::to_vec(&preparation.tunnel).unwrap().len() > 16 * 1024);
        let message = PublicationLeaseMessage::Ready {
            generation: preparation.generation,
            tunnel_id: preparation.tunnel.id,
        };
        assert!(serde_json::to_vec(&message).unwrap().len() < 256);
        let (mut writer, mut reader) = tokio::io::duplex(7);
        tokio::time::timeout(TEST_LIMIT, async {
            let send = async {
                write_publication_lease_message(&mut writer, &message)
                    .await
                    .unwrap();
                writer.shutdown().await.unwrap();
            };
            let receive = async {
                assert_eq!(
                    read_publication_lease_message(&mut reader).await.unwrap(),
                    Some(message.clone())
                );
                assert_eq!(
                    read_publication_lease_message(&mut reader).await.unwrap(),
                    None
                );
            };
            tokio::join!(send, receive);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn publication_frames_reject_partial_oversized_and_invalid_messages() {
        let mut partial: &[u8] = &[0, 0, 0, 20, b'{'];
        assert_eq!(
            read_publication_lease_message(&mut partial)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        let prefix = ((MAX_PUBLICATION_LEASE_FRAME_BYTES + 1) as u32).to_be_bytes();
        let mut oversized = prefix.as_slice();
        assert_eq!(
            read_publication_lease_message(&mut oversized)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let mut output = Vec::new();
        let invalid = PublicationLeaseMessage::Ready {
            generation: String::new(),
            tunnel_id: "owned-shell".into(),
        };
        assert!(
            write_publication_lease_message(&mut output, &invalid)
                .await
                .is_err()
        );
        assert!(output.is_empty());
    }

    #[tokio::test]
    async fn owner_drop_closes_lease_without_claiming_remote_confirmation() {
        with_provider(
            RetireBehavior::Immediate(None),
            |provider, requests| async move {
                let (owner, mut lease) = admitted(provider).await;
                assert!(!owner.is_closed());
                assert_eq!(owner.record().id, "owned-shell");
                assert_eq!(owner.generation(), "publication-generation");
                let debug = format!("{owner:?}");
                assert!(!debug.contains(&"c5".repeat(32)));
                assert!(!debug.contains(&"e7".repeat(32)));
                drop(owner);
                observe_eof(&mut lease).await;
                assert!(requests.lock().unwrap().is_empty());
            },
        )
        .await;
    }

    #[tokio::test]
    async fn retirement_confirms_exact_owner_once_and_keeps_socket_until_result() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let behavior = RetireBehavior::Delayed {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        };
        with_provider(behavior, move |provider, requests| async move {
            let (owner, mut lease) = admitted(provider).await;
            let retirement = Some(TunnelRetirement {
                resource_id: "shells".into(),
                key: "owned-shell".into(),
                value: b"inactive".to_vec(),
            });
            let mut closing = Box::pin(owner.close(retirement.clone()));
            tokio::select! {
                _ = started.notified() => {}
                result = &mut closing => panic!("retired before release: {result:?}"),
            }
            assert!(!owner.is_closed());
            release.notify_one();
            closing.await.unwrap();
            assert!(owner.is_closed());
            observe_eof(&mut lease).await;
            owner.close(retirement.clone()).await.unwrap();
            assert_eq!(
                *requests.lock().unwrap(),
                vec![Retirement {
                    tunnel_id: "owned-shell".into(),
                    control_capability: control_capability(),
                    generation: "publication-generation".into(),
                    retirement,
                }]
            );
        })
        .await;
    }

    #[tokio::test]
    async fn close_without_metadata_cannot_confirm_a_later_metadata_write() {
        with_provider(
            RetireBehavior::Immediate(None),
            |provider, requests| async move {
                let (owner, mut lease) = admitted(provider).await;
                owner.close(None).await.unwrap();
                observe_eof(&mut lease).await;
                let retirement = TunnelRetirement {
                    resource_id: "shells".into(),
                    key: "owned-shell".into(),
                    value: b"inactive".to_vec(),
                };
                assert!(matches!(
                    owner.close(Some(retirement)).await,
                    Err(Error::Rejected { code, .. })
                        if code == "publication_retirement_unconfirmed"
                ));
                assert!(owner.is_closed());
                let recorded = requests.lock().unwrap();
                assert_eq!(recorded.len(), 1);
                assert_eq!(recorded[0].retirement, None);
            },
        )
        .await;
    }

    #[tokio::test]
    async fn confirmed_metadata_write_can_be_repeated_without_another_rpc() {
        with_provider(
            RetireBehavior::Immediate(None),
            |provider, requests| async move {
                let (owner, mut lease) = admitted(provider).await;
                let retirement = TunnelRetirement {
                    resource_id: "shells".into(),
                    key: "owned-shell".into(),
                    value: b"inactive".to_vec(),
                };
                owner.close(Some(retirement.clone())).await.unwrap();
                observe_eof(&mut lease).await;
                owner.close(Some(retirement.clone())).await.unwrap();
                owner.close(None).await.unwrap();
                assert!(owner.is_closed());
                let recorded = requests.lock().unwrap();
                assert_eq!(recorded.len(), 1);
                assert_eq!(recorded[0].retirement, Some(retirement));
            },
        )
        .await;
    }

    #[tokio::test]
    async fn confirmed_metadata_write_cannot_confirm_a_different_write() {
        with_provider(
            RetireBehavior::Immediate(None),
            |provider, requests| async move {
                let (owner, mut lease) = admitted(provider).await;
                let first = TunnelRetirement {
                    resource_id: "shells".into(),
                    key: "owned-shell".into(),
                    value: b"inactive-a".to_vec(),
                };
                let different = TunnelRetirement {
                    value: b"inactive-b".to_vec(),
                    ..first.clone()
                };
                owner.close(Some(first.clone())).await.unwrap();
                observe_eof(&mut lease).await;
                assert!(matches!(
                    owner.close(Some(different)).await,
                    Err(Error::Rejected { code, .. })
                        if code == "publication_retirement_unconfirmed"
                ));
                owner.close(Some(first.clone())).await.unwrap();
                assert!(owner.is_closed());
                let recorded = requests.lock().unwrap();
                assert_eq!(recorded.len(), 1);
                assert_eq!(recorded[0].retirement, Some(first));
            },
        )
        .await;
    }

    #[tokio::test]
    async fn failed_retirement_closes_local_lease_and_does_not_turn_retry_into_success() {
        with_provider(
            RetireBehavior::Immediate(Some("storage_failed")),
            |provider, requests| async move {
                let (owner, mut lease) = admitted(provider).await;
                assert!(matches!(
                    owner.close(None).await,
                    Err(Error::Rejected { code, .. }) if code == "storage_failed"
                ));
                assert!(owner.is_closed());
                observe_eof(&mut lease).await;
                assert!(owner.close(None).await.is_err());
                assert_eq!(requests.lock().unwrap().len(), 2);
            },
        )
        .await;
    }

    #[tokio::test]
    async fn canceled_retirement_future_permanently_closes_lease() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let behavior = RetireBehavior::Delayed {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        };
        with_provider(behavior, move |provider, requests| async move {
            let (owner, mut lease) = admitted(provider).await;
            let mut closing = Box::pin(owner.close(None));
            tokio::select! {
                _ = started.notified() => {}
                result = &mut closing => panic!("retired before cancellation: {result:?}"),
            }
            drop(closing);
            assert!(owner.is_closed());
            observe_eof(&mut lease).await;
            release.notify_one();
            assert_eq!(requests.lock().unwrap().len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn canceled_admission_closes_authenticated_socket_without_id_based_retirement() {
        with_provider(
            RetireBehavior::Immediate(None),
            |provider, requests| async move {
                let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
                let preparation = prepared(listener.local_addr().unwrap().port());
                let authenticated = Notify::new();
                let server = async {
                    let mut lease = accept_lease(listener).await;
                    authenticated.notify_one();
                    observe_eof(&mut lease).await;
                };
                let client = async {
                    let mut admission = Box::pin(OwnedTunnelPublication::attach(
                        provider,
                        preparation,
                        control_capability(),
                    ));
                    tokio::select! {
                        _ = authenticated.notified() => {}
                        result = &mut admission => panic!("admitted without Ready: {result:?}"),
                    }
                    drop(admission);
                };
                tokio::join!(server, client);
                assert!(requests.lock().unwrap().is_empty());
            },
        )
        .await;
    }

    #[tokio::test]
    async fn mismatched_generation_or_tunnel_closes_admission_socket() {
        with_provider(
            RetireBehavior::Immediate(None),
            |provider, requests| async move {
                for message in [
                    PublicationLeaseMessage::Ready {
                        generation: "different-generation".into(),
                        tunnel_id: "owned-shell".into(),
                    },
                    PublicationLeaseMessage::Ready {
                        generation: "publication-generation".into(),
                        tunnel_id: "different-shell".into(),
                    },
                ] {
                    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
                    let preparation = prepared(listener.local_addr().unwrap().port());
                    let server = async {
                        let mut lease = accept_lease(listener).await;
                        write_publication_lease_message(&mut lease, &message)
                            .await
                            .unwrap();
                        observe_eof(&mut lease).await;
                    };
                    let client = async {
                        assert!(matches!(
                            OwnedTunnelPublication::attach(
                                provider.event_client().await.unwrap(),
                                preparation,
                                control_capability(),
                            )
                            .await,
                            Err(Error::Protocol(message))
                                if message == "publication admission identity changed"
                        ));
                    };
                    tokio::join!(server, client);
                }
                assert!(requests.lock().unwrap().is_empty());
            },
        )
        .await;
    }

    #[tokio::test]
    async fn canceling_queued_close_drops_lease_while_active_retirement_stays_owned() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let behavior = RetireBehavior::Delayed {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        };
        with_provider(behavior, move |provider, requests| async move {
            let (owner, mut lease) = admitted(provider).await;
            let mut first = Box::pin(owner.close(None));
            tokio::select! {
                _ = started.notified() => {}
                result = &mut first => panic!("retired before release: {result:?}"),
            }
            let mut second = Box::pin(owner.close(None));
            tokio::select! {
                biased;
                result = &mut second => panic!("concurrent retirement did not wait: {result:?}"),
                _ = std::future::ready(()) => {}
            }
            assert!(!owner.is_closed());
            drop(second);
            assert!(owner.is_closed());
            observe_eof(&mut lease).await;
            assert_eq!(requests.lock().unwrap().len(), 1);
            release.notify_one();
            first.await.unwrap();
            owner.close(None).await.unwrap();
            assert_eq!(requests.lock().unwrap().len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn concurrent_close_calls_serialize_and_confirm_once() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let behavior = RetireBehavior::Delayed {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        };
        with_provider(behavior, move |provider, requests| async move {
            let (owner, mut lease) = admitted(provider).await;
            let mut first = Box::pin(owner.close(None));
            tokio::select! {
                _ = started.notified() => {}
                result = &mut first => panic!("retired before release: {result:?}"),
            }
            let mut second = Box::pin(owner.close(None));
            tokio::select! {
                biased;
                result = &mut second => panic!("concurrent retirement did not wait: {result:?}"),
                _ = std::future::ready(()) => {}
            }
            assert_eq!(requests.lock().unwrap().len(), 1);
            release.notify_one();
            let (first_result, second_result) = tokio::join!(first, second);
            first_result.unwrap();
            second_result.unwrap();
            assert!(owner.is_closed());
            observe_eof(&mut lease).await;
            assert_eq!(requests.lock().unwrap().len(), 1);
        })
        .await;
    }
}
