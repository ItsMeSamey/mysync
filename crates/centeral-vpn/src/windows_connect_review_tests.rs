use super::*;
use centeral_sdk::underlay::{
    LeaseBinding, PrepareUnderlay, RetireUnderlayOperationsThrough, UnderlayPhase,
    UnderlayProviderIdentity, UnderlayStatus, WindowsActivationUnavailableReason,
    WindowsProcessStamp, WindowsUnderlayProviderIdentity, WindowsUnderlayRequest,
    WindowsUnderlayResponse,
};
use centeral_sdk::vpn::ClientDnsPolicy;
use centeral_sdk::{
    Endpoint,
    protocol::{AppRecord, ConnectionPolicy, Request as SdkRequest, Response},
};
use std::sync::{
    Mutex, OnceLock,
    atomic::{
        AtomicBool,
        Ordering::{Acquire, Release},
    },
};
use std::time::UNIX_EPOCH;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

const APP: &str = "com.smallthingz.centeral.network.qa";
const SESSION: &str = "offline-review-original-session";
const MAX_FRAME: usize = 64 * 1024;

#[derive(serde::Deserialize)]
struct Envelope {
    token: String,
    app_id: String,
    request: SdkRequest,
}

#[derive(Debug, PartialEq, Eq)]
enum JournalStep {
    Allocated,
    SessionReturned,
    Retired,
}

#[derive(Default)]
struct JournalProbe(Mutex<Vec<JournalStep>>);

fn operation() -> SessionOperationId {
    SessionOperationId {
        namespace: "34".repeat(16),
        sequence: 1,
    }
}

impl AdmissionJournal for JournalProbe {
    async fn allocate(&self, _: &Request) -> Result<Intent> {
        panic!("public client must allocate a bound admission")
    }

    async fn allocate_bound(
        &self,
        request: &Request,
        provider: &ProviderBinding,
    ) -> Result<Intent> {
        assert_eq!(provider.app_id, APP);
        assert_eq!(provider.identity, host_identity(request));
        self.0.lock().unwrap().push(JournalStep::Allocated);
        Ok(Intent {
            operation: operation(),
            request: request.clone(),
        })
    }

    async fn session_returned(&self, expected: &SessionOperationId, session: &str) -> Result<()> {
        assert_eq!(expected, &operation());
        assert_eq!(session, SESSION);
        self.0.lock().unwrap().push(JournalStep::SessionReturned);
        Ok(())
    }

    async fn retired(&self, expected: &SessionOperationId) -> Result<()> {
        assert_eq!(expected, &operation());
        self.0.lock().unwrap().push(JournalStep::Retired);
        Ok(())
    }
}

struct UnreachableRoute;

impl ClientRouteBackend for UnreachableRoute {
    type Lease = Self;

    async fn acquire(
        &mut self,
        _: &ExitNetwork,
        _: &TransportExclusionGuard,
        _: StopContext,
        _: Instant,
    ) -> Acquisition<Self::Lease> {
        panic!("a denied Windows policy reached route acquisition")
    }
}

impl ClientNetworkLease for UnreachableRoute {
    fn stop_packets(&self) {
        unreachable!()
    }
    async fn recv(&self, _: &mut [u8]) -> io::Result<usize> {
        unreachable!()
    }
    async fn send(&self, _: &[u8]) -> io::Result<usize> {
        unreachable!()
    }
    async fn suspend_forwarding(&mut self) -> Suspension {
        unreachable!()
    }
    async fn shutdown(&mut self) -> RouteClosure {
        unreachable!()
    }
    async fn finish_after_exclusion(&mut self, _: &ReleasedUnderlayProof) -> Option<RouteClosure> {
        unreachable!()
    }
    fn lifecycle_failed(&self) -> bool {
        unreachable!()
    }
}

fn host_identity(request: &Request) -> UnderlayProviderIdentity {
    UnderlayProviderIdentity {
        provider_instance_id: "ab".repeat(32),
        provider_generation: 4,
        account_id: request.own_account.clone(),
        provider_uid: 901,
        provider_pid: 812,
    }
}

fn windows_identity(request: &Request) -> WindowsUnderlayProviderIdentity {
    let identity = host_identity(request);
    WindowsUnderlayProviderIdentity {
        provider_instance_id: identity.provider_instance_id,
        provider_generation: identity.provider_generation,
        account_id: identity.account_id,
        process: WindowsProcessStamp {
            pid: identity.provider_pid,
            creation_filetime: 150,
            user_sid: vec![1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0],
        },
    }
}

fn original_provider(request: &Request) -> WindowsProviderBinding {
    serde_json::from_value(serde_json::json!({
        "app_id": APP,
        "identity": windows_identity(request),
    }))
    .unwrap()
}

async fn serve(
    listener: TcpListener,
    request: &Request,
    network: &ExitNetwork,
    expires: u64,
    positive: Option<&Positive>,
) {
    let session = SessionRecord {
        id: SESSION.into(),
        owner_app: APP.into(),
        target: request.target(),
        protocol: PROTOCOL.into(),
        transport: SessionTransport::Datagram,
        status: SessionStatus::Open,
        metadata: BTreeMap::new(),
        created_at: 0,
    };
    let peer = SessionPeerRecord {
        session_id: SESSION.into(),
        account_public_key: request.exit_account.clone(),
        device_id: request.exit_device.clone(),
        initiated_by_local: true,
    };
    let mut configured = None;
    let mut reviewed = false;
    let mut closed = false;
    let mut pending_event = 0;
    let mut hello_nonce = None;
    let mut established = false;
    loop {
        let (mut socket, _) = listener.accept().await.unwrap();
        let length = socket.read_u32().await.unwrap() as usize;
        assert!(
            length <= MAX_FRAME,
            "unexpected packet-lane connection or oversized control"
        );
        let mut bytes = vec![0; length];
        socket.read_exact(&mut bytes).await.unwrap();
        let envelope: Envelope =
            serde_json::from_slice(&bytes).expect("ordinary SDK control envelope");
        assert_eq!(envelope.app_id, APP);
        assert_eq!(envelope.token, "de".repeat(32));
        let mut retired = false;
        let reply = match envelope.request {
            SdkRequest::Ping => Response::Pong,
            SdkRequest::GetIdentity => Response::Identity {
                public_key: request.own_account.clone(),
                connection_policy: ConnectionPolicy::Open,
            },
            SdkRequest::GetUnderlayProviderIdentity => {
                Response::UnderlayProviderIdentity(host_identity(request))
            }
            SdkRequest::RegisterApp(app) => {
                assert_eq!(app.protocols, [PROTOCOL]);
                Response::App(AppRecord {
                    id: APP.into(),
                    display_name: app.display_name,
                    protocols: app.protocols,
                })
            }
            SdkRequest::OpenSessionIdempotent {
                operation: op,
                target,
                protocol,
                transport,
                metadata,
            } => {
                assert_eq!(op, operation());
                assert_eq!(target, session.target);
                assert_eq!(protocol, PROTOCOL);
                assert_eq!(transport, SessionTransport::Datagram);
                assert!(metadata.is_empty());
                Response::Session(session.clone())
            }
            SdkRequest::GetSessionPeer { session_id } => {
                assert_eq!(session_id, SESSION);
                Response::SessionPeer(peer.clone())
            }
            SdkRequest::SessionSendDatagram {
                session_id,
                payload,
            } => {
                assert_eq!(session_id, SESSION);
                match Control::decode(&payload).unwrap() {
                    Control::Hello { nonce, access } => {
                        assert_eq!(access, request.access);
                        assert!(configured.is_none() && !reviewed);
                        hello_nonce = Some(nonce.clone());
                        pending_event = 1;
                        configured = Some(Control::Configured {
                            nonce,
                            network: network.clone(),
                            access,
                        });
                    }
                    Control::Ready { nonce } => {
                        let state = positive.expect("denied operation must never send Ready");
                        assert!(state.effective.load(Acquire));
                        assert!(reviewed && !established);
                        assert_eq!(hello_nonce.as_deref(), Some(nonce.as_str()));
                        pending_event = 2;
                        configured = Some(Control::Established { nonce });
                    }
                    other => panic!("unexpected negotiation control: {other:?}"),
                }
                Response::Applied
            }
            SdkRequest::WaitEvents { after_sequence, .. } => {
                assert!(pending_event > 0);
                assert_eq!(after_sequence, pending_event - 1);
                let payload = configured
                    .take()
                    .expect("matching control before event wait")
                    .encode()
                    .unwrap();
                established = pending_event == 2;
                Response::Events(vec![EventRecord {
                    sequence: pending_event,
                    created_at: 0,
                    event: Event::SessionDatagram {
                        session_id: SESSION.into(),
                        payload,
                    },
                }])
            }
            SdkRequest::WindowsUnderlay {
                request: WindowsUnderlayRequest::Identity,
            } => Response::WindowsUnderlay(WindowsUnderlayResponse::Identity(windows_identity(
                request,
            ))),
            SdkRequest::WindowsUnderlay {
                request: WindowsUnderlayRequest::ReviewActivation { intent },
            } => {
                assert!(!reviewed && !closed);
                assert_eq!(intent.operation_id, operation());
                let original = windows_identity(request);
                assert_eq!(intent.provider_instance_id, original.provider_instance_id);
                assert_eq!(intent.provider_generation, original.provider_generation);
                assert_eq!(intent.account_id, request.own_account);
                assert_eq!(intent.session_id, SESSION);
                assert_eq!(intent.peer_account_id, peer.account_public_key);
                assert_eq!(intent.peer_id, peer.device_id);
                assert_eq!(&intent.configuration.network, network);
                assert_eq!(intent.configuration.access, request.access);
                assert_eq!(intent.configuration.dns_policy, ClientDnsPolicy::ExitOnly);
                assert_eq!(intent.configuration.expires_at_unix_seconds, expires);
                assert_eq!(intent.config_digest, intent.configuration.digest().unwrap());
                reviewed = true;
                if let Some(state) = positive {
                    assert!(state.reviewed.set(lease_binding(&intent)).is_ok());
                    Response::WindowsUnderlay(WindowsUnderlayResponse::ActivationCanAttempt {
                        owner_app_id: APP.into(),
                        intent,
                    })
                } else {
                    Response::WindowsUnderlay(WindowsUnderlayResponse::ActivationUnavailable {
                        owner_app_id: APP.into(),
                        intent,
                        reason: WindowsActivationUnavailableReason::DnsPolicyUnavailable,
                    })
                }
            }
            SdkRequest::WindowsUnderlay {
                request: WindowsUnderlayRequest::Get { query },
            } => {
                let state = positive.expect("refusal cannot enter original status");
                let binding = state.reviewed.get().unwrap();
                assert_eq!(query.operation_id, binding.operation_id);
                assert_eq!(query.provider_instance_id, binding.provider_instance_id);
                assert_eq!(query.provider_generation, binding.provider_generation);
                state.status_checked.store(true, Release);
                Response::WindowsUnderlay(WindowsUnderlayResponse::Status {
                    owner_app_id: APP.into(),
                    query,
                    status: Some(underlay_status(binding.clone(), UnderlayPhase::Ready)),
                })
            }
            SdkRequest::WindowsUnderlay {
                request: WindowsUnderlayRequest::Stop { binding },
            } => {
                let state = positive.unwrap();
                assert_eq!(Some(&binding), state.reviewed.get());
                assert!(state.routes_restored.load(Acquire) && state.lane_closed.load(Acquire));
                state.exclusion_released.store(true, Release);
                Response::WindowsUnderlay(WindowsUnderlayResponse::Stopped(underlay_status(
                    binding,
                    UnderlayPhase::Closed,
                )))
            }
            SdkRequest::WindowsUnderlay {
                request: WindowsUnderlayRequest::Retire { retirement },
            } => {
                let state = positive.unwrap();
                assert!(closed && state.finalized.load(Acquire));
                assert_eq!(retirement, retirement_for(state.reviewed.get().unwrap()));
                state.underlay_retired.store(true, Release);
                Response::WindowsUnderlay(WindowsUnderlayResponse::Retired {
                    owner_app_id: APP.into(),
                    retirement,
                })
            }
            SdkRequest::BindVpnPacketLane { binding } => {
                let state = positive.expect("denied operation must never bind a packet lane");
                assert!(established && state.effective.load(Acquire));
                assert_eq!(binding.version, centeral_sdk::vpn_packet_lane::VERSION);
                assert_eq!(binding.operation, operation());
                assert_eq!(binding.account_public_key, request.own_account);
                assert_eq!(binding.session_id, SESSION);
                assert_eq!(binding.peer_account, request.exit_account);
                assert_eq!(binding.peer_device, request.exit_device);
                assert_eq!(binding.access, request.access);
                assert_eq!(&binding.network, network);
                assert_eq!(Some(binding.handshake_nonce), hello_nonce);
                assert_eq!(binding.after_sequence, 2);
                reply_json(&mut socket, &Response::Applied).await;
                serve_binary(socket, state, network.ipv4, binding.after_sequence).await;
                continue;
            }
            SdkRequest::CloseSession { session_id } => {
                assert!(reviewed && !closed);
                assert_eq!(session_id, SESSION);
                closed = true;
                if let Some(state) = positive {
                    assert!(state.finalized.load(Acquire));
                }
                Response::Applied
            }
            SdkRequest::RetireSessionOperationsThrough { namespace, through } => {
                assert!(reviewed && closed);
                assert_eq!(namespace, operation().namespace);
                assert_eq!(through, operation().sequence);
                if let Some(state) = positive {
                    assert!(state.underlay_retired.load(Acquire));
                }
                retired = true;
                Response::Applied
            }
            other => panic!("unexpected SDK request during policy refusal: {other:?}"),
        };
        reply_json(&mut socket, &reply).await;
        if retired {
            return;
        }
    }
}

#[tokio::test]
async fn public_client_reports_windows_dns_policy_refusal_and_retires_without_routing() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let sdk = Client::from_pinned_endpoint(
        APP,
        Endpoint {
            port: listener.local_addr().unwrap().port(),
            token: "de".repeat(32),
        },
    )
    .unwrap();
    let request = Request {
        own_account: "11".repeat(32),
        owner_epoch: 7,
        exit_account: "22".repeat(32),
        exit_device: "fixture-exit".into(),
        access: ExitDestinationPolicy::InternetOnly,
        system_dns: None,
    };
    let network = ExitNetwork {
        mtu: 1280,
        ipv4: Ipv4Addr::new(100, 90, 0, 2),
        ipv6: None,
        dns: vec![Ipv4Addr::new(1, 1, 1, 1).into()],
        dns_service: None,
    };
    let expires = UNIX_EPOCH.elapsed().unwrap().as_secs() + 60;
    let authority = super::windows_connect_review::WindowsConnectReview::new(
        request.access,
        ClientDnsPolicy::ExitOnly,
        expires,
    )
    .bind_original(&original_provider(&request));
    let journal = Arc::new(JournalProbe::default());
    let (_stop, user_stop) = watch::channel(false);
    let (_owner, owner_revoked) = watch::channel(None);
    let (status, observed) = watch::channel(Status::Connecting);
    let signals = LifecycleSignals {
        user_stop,
        owner_revoked,
        status,
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            run(
                &sdk,
                request.clone(),
                journal.clone(),
                authority,
                UnreachableRoute,
                signals
            ),
            serve(listener, &request, &network, expires, None)
        )
    })
    .await
    .expect("both client and original fixture must terminate");
    let completion = result.expect("the original session must return owned cleanup");
    let failure = Failure::DnsPolicyUnavailable {
        policy: ClientDnsPolicy::ExitOnly,
    };
    assert!(completion.complete);
    assert_eq!(completion.cleanup.outcome.terminal, Some(failure));
    assert!(completion.cleanup.outcome.session_closed);
    assert!(completion.cleanup.outcome.operation_retired);
    assert!(completion.cleanup.outcome.journal_finalized);
    assert!(matches!(*observed.borrow(), Status::Failed(reason) if reason == failure));
    assert_eq!(
        *journal.0.lock().unwrap(),
        [
            JournalStep::Allocated,
            JournalStep::SessionReturned,
            JournalStep::Retired
        ]
    );
}

#[cfg(not(windows))]
#[tokio::test]
async fn system_dns_mismatched_open_retains_original_operation_without_closing_returned_id() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let sdk = Client::from_pinned_endpoint(
        APP,
        Endpoint {
            port: listener.local_addr().unwrap().port(),
            token: "de".repeat(32),
        },
    )
    .unwrap();
    let report = HostAvailabilityObservation {
        generation: 19,
        availability: HostAvailability::Accepting,
        valid_for_millis: 2_000,
        system_dns: Some(SystemDnsOffer {
            endpoint: "100.103.0.53".parse().unwrap(),
            revision: 17,
        }),
    };
    let mut request = request_for_system_dns_test();
    request.system_dns = SystemDnsReview::observed(
        "local-device",
        &request.exit_account,
        &request.exit_device,
        &report,
    );
    let mut metadata = request.session_metadata();
    metadata.insert("vpn_dns_revision".into(), "18".into());
    let mismatched = SessionRecord {
        id: "mismatched-session".into(),
        owner_app: APP.into(),
        target: request.target(),
        protocol: PROTOCOL.into(),
        transport: SessionTransport::Datagram,
        status: SessionStatus::Open,
        metadata,
        created_at: 0,
    };
    let journal = Arc::new(JournalProbe::default());
    let (_stop, user_stop) = watch::channel(false);
    let (_owner, owner_revoked) = watch::channel(None);
    let (status, _) = watch::channel(Status::Connecting);
    let signals = LifecycleSignals {
        user_stop,
        owner_revoked,
        status,
    };
    let serve_open = async {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let length = socket.read_u32().await.unwrap() as usize;
            assert!(length <= MAX_FRAME);
            let mut bytes = vec![0; length];
            socket.read_exact(&mut bytes).await.unwrap();
            let envelope: Envelope = serde_json::from_slice(&bytes).unwrap();
            let reply = match envelope.request {
                SdkRequest::Ping => Response::Pong,
                SdkRequest::GetIdentity => Response::Identity {
                    public_key: request.own_account.clone(),
                    connection_policy: ConnectionPolicy::Open,
                },
                SdkRequest::GetUnderlayProviderIdentity => {
                    Response::UnderlayProviderIdentity(host_identity(&request))
                }
                SdkRequest::RegisterApp(app) => Response::App(AppRecord {
                    id: APP.into(),
                    display_name: app.display_name,
                    protocols: app.protocols,
                }),
                SdkRequest::ObserveVpnHostAvailability { .. } => {
                    Response::VpnHostAvailability(Some(report.clone()))
                }
                SdkRequest::OpenSessionIdempotent {
                    operation: op,
                    metadata,
                    ..
                } => {
                    assert_eq!(op, operation());
                    assert_eq!(metadata, request.session_metadata());
                    Response::Session(mismatched.clone())
                }
                SdkRequest::GetSessionOperation { operation: op } => {
                    assert_eq!(op, operation());
                    reply_json(
                        &mut socket,
                        &Response::SessionOperation(Some(mismatched.clone())),
                    )
                    .await;
                    break;
                }
                other => panic!(
                    "mismatched original operation cannot authorize another command: {other:?}"
                ),
            };
            reply_json(&mut socket, &reply).await;
        }
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            run(
                &sdk,
                request.clone(),
                journal.clone(),
                NoExactExclusion,
                UnreachableRoute,
                signals
            ),
            serve_open
        )
    })
    .await
    .unwrap();
    let completion = result.unwrap();
    assert!(!completion.complete && completion.cleanup.session.is_none());
    assert!(
        !completion.cleanup.outcome.session_closed && !completion.cleanup.outcome.operation_retired
    );
    assert_eq!(*journal.0.lock().unwrap(), [JournalStep::Allocated]);
}

#[cfg(not(windows))]
fn request_for_system_dns_test() -> Request {
    Request {
        own_account: "11".repeat(32),
        owner_epoch: 7,
        exit_account: "22".repeat(32),
        exit_device: "fixture-exit".into(),
        access: ExitDestinationPolicy::InternetOnly,
        system_dns: None,
    }
}

struct Positive {
    reviewed: OnceLock<LeaseBinding>,
    status_checked: AtomicBool,
    effective: AtomicBool,
    packet_delivered: tokio::sync::Notify,
    packets_stopped: tokio::sync::Notify,
    lane_closed: AtomicBool,
    routes_restored: AtomicBool,
    exclusion_released: AtomicBool,
    finalized: AtomicBool,
    underlay_retired: AtomicBool,
    stop: watch::Sender<bool>,
    revocation: watch::Sender<bool>,
}

impl Positive {
    fn new(stop: watch::Sender<bool>) -> Self {
        let (revocation, _) = watch::channel(false);
        Self {
            reviewed: OnceLock::new(),
            status_checked: false.into(),
            effective: false.into(),
            packet_delivered: Default::default(),
            packets_stopped: Default::default(),
            lane_closed: false.into(),
            routes_restored: false.into(),
            exclusion_released: false.into(),
            finalized: false.into(),
            underlay_retired: false.into(),
            stop,
            revocation,
        }
    }
}

fn lease_binding(intent: &PrepareUnderlay) -> LeaseBinding {
    LeaseBinding {
        provider_instance_id: intent.provider_instance_id.clone(),
        provider_generation: intent.provider_generation,
        account_id: intent.account_id.clone(),
        session_id: intent.session_id.clone(),
        owner_app_id: APP.into(),
        peer_account_id: intent.peer_account_id.clone(),
        peer_id: intent.peer_id.clone(),
        operation_id: intent.operation_id.clone(),
        lease_id: "fixture-original-underlay".into(),
        underlay_epoch: 3,
        config_digest: intent.config_digest.clone(),
    }
}

fn underlay_status(binding: LeaseBinding, phase: UnderlayPhase) -> UnderlayStatus {
    UnderlayStatus {
        binding,
        phase,
        coverage_revision: 1,
        helper_bound: phase == UnderlayPhase::Ready,
        cleanup_pending: false,
        diagnostics: vec![],
    }
}

fn retirement_for(binding: &LeaseBinding) -> RetireUnderlayOperationsThrough {
    RetireUnderlayOperationsThrough {
        provider_instance_id: binding.provider_instance_id.clone(),
        provider_generation: binding.provider_generation,
        namespace: binding.operation_id.namespace.clone(),
        through: binding.operation_id.sequence,
    }
}

struct PositiveActivation(Arc<Positive>);

impl WindowsReviewedActivation for PositiveActivation {
    async fn activate(
        &mut self,
        sdk: Arc<Client>,
        peer: &SessionPeerRecord,
        identity: WindowsUnderlayProviderIdentity,
        intent: PrepareUnderlay,
    ) -> Protection {
        let binding = lease_binding(&intent);
        assert_eq!(Some(&binding), self.0.reviewed.get());
        assert_eq!(identity.provider_instance_id, intent.provider_instance_id);
        assert_eq!(identity.provider_generation, intent.provider_generation);
        assert_eq!(identity.account_id, intent.account_id);
        let owner = PositiveLifetime {
            sdk: sdk.clone(),
            binding: binding.clone(),
            closed: None,
        };
        let mut proof = retain_windows_operation(
            sdk,
            peer.clone(),
            self.0.revocation.subscribe(),
            Box::new(owner),
        );
        proof
            .verify_windows_socket_protection(&intent, &binding)
            .await
            .unwrap();
        Protection::Ready(proof)
    }
}

struct PositiveLifetime {
    sdk: Arc<Client>,
    binding: LeaseBinding,
    closed: Option<UnderlayStatus>,
}

impl ExclusionLifetime for PositiveLifetime {
    fn release(&mut self) -> Pin<Box<dyn Future<Output = Result<bool>> + Send + '_>> {
        Box::pin(async move {
            let status = self
                .sdk
                .stop_windows_underlay(self.binding.clone())
                .await
                .unwrap();
            assert_eq!(status.binding, self.binding);
            assert_eq!(status.phase, UnderlayPhase::Closed);
            self.closed = Some(status);
            Ok(true)
        })
    }
    fn closed_status(&self) -> Option<UnderlayStatus> {
        self.closed.clone()
    }
    fn retire_after_session(&mut self) -> Pin<Box<dyn Future<Output = Result<bool>> + Send + '_>> {
        Box::pin(async move {
            assert!(self.closed.is_some());
            self.sdk
                .retire_windows_underlay_operations_through(retirement_for(&self.binding))
                .await
                .unwrap();
            Ok(true)
        })
    }
}

struct PreparedRoute(Arc<Positive>);
struct OriginalLease {
    state: Arc<Positive>,
    address: Ipv4Addr,
}

impl ClientRouteBackend for PreparedRoute {
    type Lease = OriginalLease;

    async fn acquire(
        &mut self,
        network: &ExitNetwork,
        proof: &TransportExclusionGuard,
        stop: StopContext,
        _: Instant,
    ) -> Acquisition<Self::Lease> {
        assert!(self.0.status_checked.load(Acquire));
        assert!(proof.valid_for_underlay(self.0.reviewed.get().unwrap()));
        assert!(!stop.requested());
        tokio::task::yield_now().await;
        self.0.effective.store(true, Release);
        Acquisition::Ready(OriginalLease {
            state: self.0.clone(),
            address: network.ipv4,
        })
    }
}

fn closure() -> RouteClosure {
    RouteClosure {
        packets_stopped: true,
        workers_joined: true,
        tun_closed: true,
        routes_restored: true,
        dns_restored: true,
    }
}

impl ClientNetworkLease for OriginalLease {
    fn stop_packets(&self) {
        self.state.packets_stopped.notify_one();
    }
    async fn recv(&self, _: &mut [u8]) -> io::Result<usize> {
        std::future::pending().await
    }
    async fn send(&self, packet: &[u8]) -> io::Result<usize> {
        assert_eq!(packet, incoming_packet(self.address));
        assert!(!*self.state.stop.borrow());
        self.state.packet_delivered.notify_one();
        Ok(packet.len())
    }
    async fn suspend_forwarding(&mut self) -> Suspension {
        panic!("explicit Stop must disable")
    }
    async fn shutdown(&mut self) -> RouteClosure {
        assert!(self.state.lane_closed.load(Acquire));
        self.state.routes_restored.store(true, Release);
        closure()
    }
    async fn finish_after_exclusion(
        &mut self,
        proof: &ReleasedUnderlayProof,
    ) -> Option<RouteClosure> {
        assert!(proof.valid_for(self.state.reviewed.get().unwrap()));
        assert!(self.state.exclusion_released.load(Acquire));
        self.state.finalized.store(true, Release);
        Some(closure())
    }
    fn lifecycle_failed(&self) -> bool {
        false
    }
}

async fn reply_json(socket: &mut TcpStream, reply: &Response) {
    let reply = serde_json::to_vec(reply).unwrap();
    socket
        .write_u32(reply.len().try_into().unwrap())
        .await
        .unwrap();
    socket.write_all(&reply).await.unwrap();
}

fn incoming_packet(destination: Ipv4Addr) -> [u8; 28] {
    let mut packet = [0; 28];
    packet[0] = 0x45;
    packet[3] = 28;
    packet[8] = 64;
    packet[9] = 17;
    packet[12..16].copy_from_slice(&[1, 1, 1, 1]);
    packet[16..20].copy_from_slice(&destination.octets());
    packet[20..22].copy_from_slice(&53_u16.to_be_bytes());
    packet[22..24].copy_from_slice(&41000_u16.to_be_bytes());
    packet[24..26].copy_from_slice(&8_u16.to_be_bytes());
    packet
}

async fn expect_binary(socket: &mut TcpStream, kind: u8, ticket: u64, cursor: u64, wait: u16) {
    let mut frame = [0; 26];
    socket.read_exact(&mut frame).await.unwrap();
    assert_eq!(&frame[..5], b"CVPB\x01");
    assert_eq!(frame[5], kind);
    assert_eq!(&frame[6..8], &[0, 0]);
    assert_eq!(&frame[8..16], &ticket.to_be_bytes());
    assert_eq!(&frame[16..24], &cursor.to_be_bytes());
    assert_eq!(&frame[24..26], &wait.to_be_bytes());
}

async fn reply_binary(
    socket: &mut TcpStream,
    kind: u8,
    ticket: u64,
    cursor: u64,
    packet: Option<[u8; 28]>,
) {
    socket.write_all(b"CVPB\x01").await.unwrap();
    socket.write_u8(kind).await.unwrap();
    socket.write_u16(u16::from(packet.is_some())).await.unwrap();
    socket.write_u64(ticket).await.unwrap();
    socket.write_u64(cursor).await.unwrap();
    socket.write_u16(0).await.unwrap();
    if let Some(packet) = packet {
        socket.write_u16(36).await.unwrap();
        socket.write_all(b"CVPN\x01\x00\x00\x1c").await.unwrap();
        socket.write_all(&packet).await.unwrap();
    }
}

async fn serve_binary(mut socket: TcpStream, state: &Positive, address: Ipv4Addr, cursor: u64) {
    use centeral_sdk::vpn_packet_lane::MAX_WAIT_MS;
    expect_binary(&mut socket, 1, 1, cursor, MAX_WAIT_MS).await;
    reply_binary(&mut socket, 1, 1, cursor, Some(incoming_packet(address))).await;
    state.packet_delivered.notified().await;
    expect_binary(&mut socket, 1, 2, cursor, MAX_WAIT_MS).await;
    // Stop while the original exchange is in flight. The client must settle it
    // before attempting a Close on the very same binary stream.
    state.stop.send_replace(true);
    state.packets_stopped.notified().await;
    reply_binary(&mut socket, 1, 2, cursor, Some(incoming_packet(address))).await;
    expect_binary(&mut socket, 2, 3, cursor, 0).await;
    reply_binary(&mut socket, 3, 3, cursor, None).await;
    state.lane_closed.store(true, Release);
    socket.shutdown().await.unwrap();
}

#[tokio::test]
async fn public_client_can_attempt_routes_before_ready_and_joins_original_binary_lane() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let sdk = Client::from_pinned_endpoint(
        APP,
        Endpoint {
            port: listener.local_addr().unwrap().port(),
            token: "de".repeat(32),
        },
    )
    .unwrap();
    let request = Request {
        own_account: "11".repeat(32),
        owner_epoch: 7,
        exit_account: "22".repeat(32),
        exit_device: "fixture-exit".into(),
        access: ExitDestinationPolicy::InternetOnly,
        system_dns: None,
    };
    let network = ExitNetwork {
        mtu: 1280,
        ipv4: Ipv4Addr::new(100, 90, 0, 2),
        ipv6: None,
        dns: vec![Ipv4Addr::new(1, 1, 1, 1).into()],
        dns_service: None,
    };
    let expires = UNIX_EPOCH.elapsed().unwrap().as_secs() + 60;
    let (stop, user_stop) = watch::channel(false);
    let (_owner, owner_revoked) = watch::channel(None);
    let (status, observed) = watch::channel(Status::Connecting);
    let signals = LifecycleSignals {
        user_stop,
        owner_revoked,
        status,
    };
    let state = Arc::new(Positive::new(stop));
    let authority = super::windows_connect_review::WindowsConnectReview::with_activation(
        request.access,
        ClientDnsPolicy::ExitOnly,
        expires,
        PositiveActivation(state.clone()),
    )
    .bind_original(&original_provider(&request))
    .with_signals(&signals);
    let journal = Arc::new(JournalProbe::default());
    let (result, ()) = tokio::time::timeout(Duration::from_secs(12), async {
        tokio::join!(
            run(
                &sdk,
                request.clone(),
                journal.clone(),
                authority,
                PreparedRoute(state.clone()),
                signals
            ),
            serve(listener, &request, &network, expires, Some(&state))
        )
    })
    .await
    .expect("original public client and socket fixture must finish");
    let completion = result.unwrap();
    let outcome = completion.cleanup.outcome;
    assert!(completion.complete);
    assert_eq!(outcome.terminal, Some(Failure::Cancelled));
    assert!(outcome.packet_lane_closed && outcome.io_workers_joined && !outcome.io_worker_failed);
    assert!(outcome.dropped_packets > 0);
    assert!(
        outcome.exclusion_released
            && outcome.backend_finalized
            && outcome.underlay_operation_retired
    );
    assert!(outcome.session_closed && outcome.operation_retired && outcome.journal_finalized);
    assert!(matches!(*observed.borrow(), Status::Stopped));
    assert_eq!(
        *journal.0.lock().unwrap(),
        [
            JournalStep::Allocated,
            JournalStep::SessionReturned,
            JournalStep::Retired
        ]
    );
}
