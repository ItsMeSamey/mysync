//! Actor/SDK Provider-route regressions. The SDK listener and controller workers
//! are real and owned; media packets and the peer are labelled fixtures. These
//! tests do not qualify WebRTC, capture, native input, WAN reachability or latency.
use super::*;
use crate::backend::BoxFuture;
use crate::controller_route::{ProviderRouteSignal, SelectedRoute};
use crate::provider_route::{RouteStopAck, RouteStopRequest};
use crate::sdk_datagram::{RouteBinding, SessionInitiator};
use crate::transport::ProviderDatagramIo;
use centeral_sdk::protocol::{
    AccountRecord, AppRecord, ConnectionPolicy, DeviceRecord, EventRecord, Request as SdkRequest,
    Response, SessionRecord, SessionStatus, SessionTransport,
};
use centeral_sdk::{Endpoint, Handler, Server};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

const LOCAL_DEVICE: &str = "provider-controller-local";
const REMOTE_DEVICE: &str = "provider-controller-remote";
const PAUSE_ACK: &[u8] = b"fixture-media-pause-ack";
const STOP_ACK: &[u8] = b"fixture-media-stop-ack";
const BLOCKED_SEND: &[u8] = b"fixture-owned-provider-send";

fn account() -> String {
    "a".repeat(64)
}
fn remote_account() -> String {
    "b".repeat(64)
}
fn remote_instance() -> String {
    "c".repeat(64)
}
fn ensure(value: bool, message: &str) -> Result<(), String> {
    if value { Ok(()) } else { Err(message.into()) }
}
async fn until(mut ready: impl FnMut() -> bool, message: &str) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    loop {
        if ready() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(message.into());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
#[derive(Clone)]
struct FixtureRequest {
    id: String,
    generation: u64,
    destination: String,
    control: bool,
    hosting: bool,
}

struct Peer {
    context: Mutex<Option<ProviderContext>>,
    local_instance: Mutex<Option<String>>,
    hold_offer: AtomicBool,
    hold_ready: AtomicBool,
    hold_acceptance: AtomicBool,
    confirmation_seen: AtomicBool,
    stream_stops: AtomicUsize,
    request: Mutex<Option<FixtureRequest>>,
    record: Mutex<Option<SessionRecord>>,
    events: Mutex<Vec<EventRecord>>,
    errors: Mutex<Vec<String>>,
    read_through: AtomicU64,
    probes: AtomicUsize,
    accepts: AtomicUsize,
    closes: AtomicUsize,
    own_stops: AtomicUsize,
    stale_stop_barrier: AtomicBool,
    ready_barrier: AtomicBool,
    own_replies: Mutex<Vec<RouteStopAck>>,
    acknowledge_stop: AtomicBool,
    blocked_send_started: AtomicBool,
    blocked_send_finished: AtomicBool,
    send_release: watch::Sender<bool>,
}
impl Peer {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            context: Mutex::new(None),
            local_instance: Mutex::new(None),
            hold_offer: AtomicBool::new(false),
            hold_ready: AtomicBool::new(false),
            hold_acceptance: AtomicBool::new(false),
            confirmation_seen: AtomicBool::new(false),
            stream_stops: AtomicUsize::new(0),
            request: Mutex::new(None),
            record: Mutex::new(None),
            events: Mutex::new(Vec::new()),
            errors: Mutex::new(Vec::new()),
            read_through: AtomicU64::new(0),
            probes: AtomicUsize::new(0),
            accepts: AtomicUsize::new(0),
            closes: AtomicUsize::new(0),
            own_stops: AtomicUsize::new(0),
            stale_stop_barrier: AtomicBool::new(false),
            ready_barrier: AtomicBool::new(false),
            own_replies: Mutex::new(Vec::new()),
            acknowledge_stop: AtomicBool::new(true),
            blocked_send_started: AtomicBool::new(false),
            blocked_send_finished: AtomicBool::new(false),
            send_release: watch::channel(false).0,
        })
    }
    fn queue(&self, event: Event) -> u64 {
        let mut events = self.events.lock().unwrap_or_else(|p| p.into_inner());
        let sequence = events.len() as u64 + 1;
        events.push(EventRecord {
            sequence,
            created_at: 0,
            event,
        });
        sequence
    }
    fn signal(&self, destination: String, body: Signal) -> Result<u64, String> {
        let envelope = Envelope {
            version: 1,
            from_instance: remote_instance(),
            to_instance: Some(destination),
            device_id: REMOTE_DEVICE.into(),
            body,
        };
        let payload = signaling::encode(&envelope)?;
        Ok(self.queue(Event::Message {
            from: remote_account(),
            target: Target::account_device(account(), LOCAL_DEVICE),
            protocol: signaling::PROTOCOL.into(),
            payload,
        }))
    }
    fn current(&self) -> Result<FixtureRequest, String> {
        self.request
            .lock()
            .map_err(|_| "Fixture request poisoned")?
            .clone()
            .ok_or_else(|| "Fixture has no accepted request".into())
    }
    fn binding(&self, request: &FixtureRequest) -> Result<RouteBinding, String> {
        let provider = self
            .context
            .lock()
            .map_err(|_| "Fixture context poisoned")?
            .clone()
            .ok_or("Fixture context was not installed")?;
        Ok(RouteBinding {
            provider,
            stream: StreamBinding {
                local_account: account(),
                remote_account: remote_account(),
                session_id: request.id.clone(),
                generation: request.generation,
            },
            local_device: LOCAL_DEVICE.into(),
            remote_device: REMOTE_DEVICE.into(),
            local_instance: request.destination.clone(),
            remote_instance: remote_instance(),
            provider_session_id: format!("owned-relay-{}", request.id),
            initiator: if request.hosting {
                SessionInitiator::Local
            } else {
                SessionInitiator::Remote
            },
            route_nonce: if request.hosting {
                self.record
                    .lock()
                    .map_err(|_| "Fixture record poisoned")?
                    .as_ref()
                    .and_then(|record| record.metadata.get("route_nonce"))
                    .cloned()
                    .ok_or("Missing local host route nonce")?
            } else {
                "e".repeat(64)
            },
        })
    }
    fn receive(&self, target: Target, payload: Vec<u8>) -> Result<(), String> {
        let envelope = signaling::decode(&payload)?;
        let discovery = matches!(&envelope.body, Signal::Discover { .. });
        ensure(
            match target {
                Target::Account { public_key } => discovery && public_key == remote_account(),
                Target::AccountDevice {
                    public_key,
                    device_id,
                } => public_key == remote_account() && device_id == REMOTE_DEVICE,
                _ => false,
            },
            "Fixture signaling lost its exact selected device",
        )?;
        ensure(
            envelope.device_id == LOCAL_DEVICE
                && (discovery
                    || envelope.to_instance.as_deref() == Some(remote_instance().as_str())),
            "Fixture signaling lost its selected workspace instance",
        )?;
        if !discovery && !matches!(&envelope.body, Signal::Probe { .. }) {
            ensure(
                envelope.from_instance == self.current()?.destination,
                "Fixture local workspace instance changed during the accepted session",
            )?;
        }
        *self
            .local_instance
            .lock()
            .map_err(|_| "Fixture instance poisoned")? = Some(envelope.from_instance.clone());
        match envelope.body {
            Signal::Available { nonce, .. } if nonce == "2".repeat(64) => {
                self.stale_stop_barrier.store(true, AtomicOrdering::SeqCst);
            }
            Signal::Available { nonce, .. } if nonce == "3".repeat(64) => {
                self.ready_barrier.store(true, AtomicOrdering::SeqCst);
            }
            Signal::Discover { nonce } => {
                self.signal(
                    envelope.from_instance,
                    Signal::Available {
                        nonce,
                        capabilities: Capabilities {
                            can_host: true,
                            can_control: true,
                            uses_system_picker: true,
                            unavailable_reason: None,
                        },
                        name: "Owned Provider-route fixture".into(),
                    },
                )?;
            }
            Signal::Probe {
                id,
                generation,
                want_control,
                sharing,
                route,
            } => {
                ensure(
                    route == SelectedRoute::ProviderRelay,
                    "Fixture expected an explicit Provider route request",
                )?;
                self.probes.fetch_add(1, AtomicOrdering::SeqCst);
                *self
                    .request
                    .lock()
                    .map_err(|_| "Fixture request poisoned")? = Some(FixtureRequest {
                    id: id.clone(),
                    generation,
                    destination: envelope.from_instance.clone(),
                    control: want_control,
                    hosting: sharing,
                });
                self.signal(
                    envelope.from_instance,
                    Signal::Challenge {
                        id,
                        nonce: "d".repeat(64),
                    },
                )?;
            }
            Signal::Confirm { id, nonce } => {
                let request = self.current()?;
                ensure(
                    request.id == id && nonce == "d".repeat(64),
                    "Fixture challenge changed",
                )?;
                self.confirmation_seen.store(true, AtomicOrdering::SeqCst);
                if self.hold_acceptance.load(AtomicOrdering::SeqCst) {
                    return Ok(());
                }
                self.signal(
                    request.destination.clone(),
                    Signal::Accepted {
                        id,
                        allow_control: request.control,
                    },
                )?;
                if !request.hosting {
                    self.request_remote_route(&request)?;
                }
            }
            Signal::Challenge { id, nonce } => {
                self.signal(envelope.from_instance, Signal::Confirm { id, nonce })?;
            }
            Signal::Accepted { id, .. } => {
                let request = self.current()?;
                ensure(
                    !request.hosting && request.id == id,
                    "Incoming Share acceptance changed",
                )?;
                self.request_remote_route(&request)?;
            }
            Signal::ProviderRoute {
                signal:
                    ProviderRouteSignal::Requested {
                        stream_id,
                        generation,
                        provider_session_id,
                        nonce,
                    },
            } => {
                let request = self.current()?;
                let binding = self.binding(&request)?;
                ensure(
                    request.hosting
                        && stream_id == request.id
                        && generation == request.generation
                        && provider_session_id == binding.provider_session_id
                        && nonce == binding.route_nonce,
                    "Local host route request changed",
                )?;
                let record = {
                    let mut records = self.record.lock().map_err(|_| "Fixture record poisoned")?;
                    let record = records.as_mut().ok_or("Missing host route record")?;
                    record.status = SessionStatus::Open;
                    record.clone()
                };
                self.queue(Event::SessionChanged(record));
            }
            Signal::ProviderRoute {
                signal:
                    ProviderRouteSignal::Ready {
                        stream_id,
                        generation,
                        provider_session_id,
                        nonce,
                    },
            } => {
                let request = self.current()?;
                let binding = self.binding(&request)?;
                ensure(
                    stream_id == binding.stream.session_id
                        && generation == binding.stream.generation
                        && provider_session_id == binding.provider_session_id
                        && nonce == binding.route_nonce,
                    "Fixture readiness lost its accepted route binding",
                )?;
                if !self.hold_ready.load(AtomicOrdering::SeqCst) {
                    self.signal(
                        request.destination.clone(),
                        Signal::ProviderRoute {
                            signal: ProviderRouteSignal::Ready {
                                stream_id,
                                generation,
                                provider_session_id,
                                nonce,
                            },
                        },
                    )?;
                }
                if !request.hosting && !self.hold_offer.load(AtomicOrdering::SeqCst) {
                    self.offer(&request)?;
                }
                // FIFO actor reply proves the preceding readiness event was handled.
                self.signal(
                    request.destination,
                    Signal::Discover {
                        nonce: "3".repeat(64),
                    },
                )?;
            }
            Signal::ProviderRoute {
                signal: ProviderRouteSignal::Stop { request: stop },
            } => {
                let current = self.current()?;
                let binding = self.binding(&current)?;
                ensure(
                    stop.stream_id == binding.stream.session_id
                        && stop.generation == binding.stream.generation
                        && stop.provider_session_id == binding.provider_session_id,
                    "Fixture Stop lost its route binding",
                )?;
                self.own_stops.fetch_add(1, AtomicOrdering::SeqCst);
                // Crossed stop uses a distinct nonce. It must be answered separately
                // from the acknowledgement for the local controller's Stop.
                let peer_stop = RouteStopRequest {
                    nonce: "f".repeat(64),
                    ..stop.clone()
                };
                self.signal(
                    current.destination.clone(),
                    Signal::ProviderRoute {
                        signal: ProviderRouteSignal::Stop { request: peer_stop },
                    },
                )?;
                if self.acknowledge_stop.load(AtomicOrdering::SeqCst) {
                    self.signal(
                        current.destination,
                        Signal::ProviderRoute {
                            signal: ProviderRouteSignal::Stopped {
                                ack: RouteStopAck {
                                    request: stop,
                                    joined: true,
                                    input_released: true,
                                },
                            },
                        },
                    )?;
                }
            }
            Signal::ProviderRoute {
                signal: ProviderRouteSignal::Stopped { ack },
            } => {
                let binding = self.binding(&self.current()?)?;
                ensure(
                    ack.request
                        == RouteStopRequest {
                            stream_id: binding.stream.session_id,
                            generation: binding.stream.generation,
                            provider_session_id: binding.provider_session_id,
                            nonce: "f".repeat(64),
                        },
                    "Fixture got an ACK for the wrong peer Stop",
                )?;
                self.own_replies
                    .lock()
                    .map_err(|_| "Fixture replies poisoned")?
                    .push(ack);
            }
            Signal::Stop { id } => {
                ensure(
                    self.current()?.id == id,
                    "Terminal Stop lost session identity",
                )?;
                self.stream_stops.fetch_add(1, AtomicOrdering::SeqCst);
            }
            Signal::Answer { .. } | Signal::Declined { .. } => {}
            _ => return Err("Unexpected Provider-route fixture signal".into()),
        }
        Ok(())
    }
    fn request_remote_route(&self, request: &FixtureRequest) -> Result<(), String> {
        let binding = self.binding(request)?;
        let record = SessionRecord {
            id: binding.provider_session_id.clone(),
            owner_app: crate::APP_ID.into(),
            target: binding.expected_target(),
            protocol: signaling::PROTOCOL.into(),
            transport: SessionTransport::Datagram,
            status: SessionStatus::Requested,
            metadata: binding.metadata(),
            created_at: 0,
        };
        *self.record.lock().map_err(|_| "Fixture record poisoned")? = Some(record.clone());
        self.signal(
            request.destination.clone(),
            Signal::ProviderRoute {
                signal: ProviderRouteSignal::Requested {
                    stream_id: request.id.clone(),
                    generation: request.generation,
                    provider_session_id: binding.provider_session_id,
                    nonce: binding.route_nonce,
                },
            },
        )?;
        self.queue(Event::SessionRequested(record));
        Ok(())
    }
    fn offer(&self, request: &FixtureRequest) -> Result<(), String> {
        self.signal(
            request.destination.clone(),
            Signal::Offer {
                id: request.id.clone(),
                description: Description {
                    sdp: "v=0\r\nfixture-provider-media-only\r\n".into(),
                    candidates: vec!["127.0.0.1:9".parse().map_err(|_| "Fixture address")?],
                },
                format: VideoFormat {
                    width: 640,
                    height: 480,
                    fps: 30,
                    sps_annex_b: vec![0, 0, 0, 1, 0x67, 0x42, 0, 0x1e],
                    pps_annex_b: vec![0, 0, 0, 1, 0x68],
                },
                control_permitted: request.control,
                control_capabilities: ControlCapabilities {
                    committed_text: false,
                    key_repeat: false,
                },
            },
        )?;
        Ok(())
    }
    fn incoming_share(&self) -> Result<String, String> {
        let request = FixtureRequest {
            id: signaling::fresh_nonce(),
            generation: 19,
            destination: self
                .local_instance
                .lock()
                .map_err(|_| "Fixture instance poisoned")?
                .clone()
                .ok_or("No discovered local instance")?,
            control: false,
            hosting: false,
        };
        *self
            .request
            .lock()
            .map_err(|_| "Fixture request poisoned")? = Some(request.clone());
        self.signal(
            request.destination,
            Signal::Probe {
                id: request.id.clone(),
                generation: request.generation,
                want_control: false,
                sharing: true,
                route: SelectedRoute::ProviderRelay,
            },
        )?;
        Ok(request.id)
    }
    fn page(&self, after: u64, limit: u32) -> Vec<EventRecord> {
        self.read_through.fetch_max(after, AtomicOrdering::SeqCst);
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|record| record.sequence > after)
            .take(limit.min(64) as usize)
            .cloned()
            .collect()
    }
    fn ignored_backlog(&self, count: usize) -> u64 {
        let mut last = 0;
        for _ in 0..count {
            last = self.queue(Event::Message {
                from: remote_account(),
                target: Target::account_device(account(), LOCAL_DEVICE),
                protocol: "fixture.ignored".into(),
                payload: Vec::new(),
            });
        }
        last
    }
    fn packet(&self, bytes: &[u8], matching: bool) -> Result<(), String> {
        let record = self
            .record
            .lock()
            .map_err(|_| "Fixture record poisoned")?
            .clone()
            .ok_or("Fixture has no route record")?;
        self.queue(Event::SessionDatagram {
            session_id: if matching {
                record.id
            } else {
                "unrelated-owned-session".into()
            },
            payload: bytes.to_vec(),
        });
        Ok(())
    }
    fn early_peer_stop(&self) -> Result<(), String> {
        let current = self.current()?;
        let binding = self.binding(&current)?;
        self.signal(
            current.destination,
            Signal::ProviderRoute {
                signal: ProviderRouteSignal::Stop {
                    request: RouteStopRequest {
                        stream_id: binding.stream.session_id,
                        generation: binding.stream.generation,
                        provider_session_id: binding.provider_session_id,
                        nonce: "f".repeat(64),
                    },
                },
            },
        )?;
        Ok(())
    }
    fn stale_peer_stop_then_barrier(&self) -> Result<(), String> {
        let current = self.current()?;
        let binding = self.binding(&current)?;
        self.signal(
            current.destination.clone(),
            Signal::ProviderRoute {
                signal: ProviderRouteSignal::Stop {
                    request: RouteStopRequest {
                        stream_id: binding.stream.session_id,
                        generation: if binding.stream.generation == 1 { 2 } else { 1 },
                        provider_session_id: binding.provider_session_id,
                        nonce: "f".repeat(64),
                    },
                },
            },
        )?;
        // A normal signaling reply is the FIFO actor-processing barrier. This
        // does not assume that polling a page means Actor consumed that page.
        self.signal(
            current.destination,
            Signal::Discover {
                nonce: "2".repeat(64),
            },
        )?;
        Ok(())
    }
    fn failure(&self, message: String) -> Response {
        self.errors
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(message.clone());
        Response::Error {
            code: "owned_fixture".into(),
            message,
        }
    }
}

struct FixtureHandler(Arc<Peer>);
impl Handler for FixtureHandler {
    async fn handle(&self, app_id: &str, request: SdkRequest) -> Response {
        if app_id != crate::APP_ID {
            return self.0.failure("Unexpected fixture app".into());
        }
        match request {
            SdkRequest::GetIdentity => Response::Identity {
                public_key: account(),
                connection_policy: ConnectionPolicy::Open,
            },
            SdkRequest::RegisterApp(registration) => Response::App(AppRecord {
                id: app_id.into(),
                display_name: registration.display_name,
                protocols: registration.protocols,
            }),
            SdkRequest::ListDevices => Response::Devices(vec![DeviceRecord {
                id: LOCAL_DEVICE.into(),
                name: "Local Provider fixture".into(),
                platform: "test".into(),
                added_at: 0,
                last_seen_at: 0,
                current: true,
                revoked: false,
            }]),
            SdkRequest::ListPeople => Response::People(vec![AccountRecord {
                public_key: remote_account(),
                display_name: Some("Owned peer".into()),
                status: ConnectionStatus::Connected,
                connected_at: Some(0),
            }]),
            SdkRequest::SendMessage {
                target,
                protocol,
                payload,
            } if protocol == signaling::PROTOCOL => match self.0.receive(target, payload) {
                Ok(()) => Response::Applied,
                Err(e) => self.0.failure(e),
            },
            SdkRequest::OpenSession {
                target,
                protocol,
                transport,
                metadata,
            } => {
                let request = match self.0.current() {
                    Ok(request) => request,
                    Err(error) => return self.0.failure(error),
                };
                if !request.hosting {
                    return self.0.failure("Viewer unexpectedly opened a route".into());
                }
                let record = SessionRecord {
                    id: format!("owned-relay-{}", request.id),
                    owner_app: crate::APP_ID.into(),
                    target,
                    protocol,
                    transport,
                    metadata,
                    created_at: 0,
                    status: SessionStatus::Requested,
                };
                *self.0.record.lock().unwrap_or_else(|p| p.into_inner()) = Some(record.clone());
                Response::Session(record)
            }
            SdkRequest::AcceptSession { session_id } => {
                let record = {
                    let mut value = self.0.record.lock().unwrap_or_else(|p| p.into_inner());
                    match value.as_mut() {
                        Some(record) if record.id == session_id => {
                            record.status = SessionStatus::Open;
                            Some(record.clone())
                        }
                        _ => None,
                    }
                };
                match record {
                    Some(record) => {
                        self.0.accepts.fetch_add(1, AtomicOrdering::SeqCst);
                        self.0.queue(Event::SessionChanged(record));
                        Response::Applied
                    }
                    None => self
                        .0
                        .failure("Accepted a different fixture session".into()),
                }
            }
            SdkRequest::SessionSendDatagram {
                session_id,
                payload,
            } => {
                let matching = self
                    .0
                    .record
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                    .is_some_and(|record| record.id == session_id);
                if !matching || payload != BLOCKED_SEND {
                    return self.0.failure("Unexpected fixture media send".into());
                }
                self.0
                    .blocked_send_started
                    .store(true, AtomicOrdering::SeqCst);
                let mut release = self.0.send_release.subscribe();
                while !*release.borrow_and_update() {
                    if release.changed().await.is_err() {
                        break;
                    }
                }
                self.0
                    .blocked_send_finished
                    .store(true, AtomicOrdering::SeqCst);
                Response::Applied
            }
            SdkRequest::CloseSession { session_id } => {
                let matching = self
                    .0
                    .record
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                    .is_some_and(|record| record.id == session_id);
                if !matching {
                    return self.0.failure("Closed a different fixture session".into());
                }
                self.0.closes.fetch_add(1, AtomicOrdering::SeqCst);
                Response::Applied
            }
            SdkRequest::PollEvents {
                after_sequence,
                limit,
            } => Response::Events(self.0.page(after_sequence, limit)),
            SdkRequest::WaitEvents {
                after_sequence,
                limit,
                timeout_ms,
            } => {
                let records = self.0.page(after_sequence, limit);
                if !records.is_empty() {
                    return Response::Events(records);
                }
                tokio::time::sleep(Duration::from_millis(timeout_ms.min(10))).await;
                Response::Events(self.0.page(after_sequence, limit))
            }
            _ => self
                .0
                .failure("Unexpected Provider-route fixture request".into()),
        }
    }
}

struct Fixture {
    directory: PathBuf,
    endpoint: Endpoint,
    peer: Arc<Peer>,
    stop: Option<oneshot::Sender<()>>,
    job: Option<JoinHandle<centeral_sdk::Result<()>>>,
}
impl Fixture {
    async fn new() -> Result<Self, String> {
        let directory = std::env::temp_dir().join(format!(
            "centeral-controller-provider-{}",
            signaling::fresh_nonce()
        ));
        let endpoint_path = directory.join("endpoint.json");
        let peer = Peer::new();
        let server = Server::bind(&endpoint_path, FixtureHandler(peer.clone()))
            .await
            .map_err(|e| e.to_string())?;
        let endpoint: Endpoint =
            serde_json::from_slice(&std::fs::read(&endpoint_path).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        *peer
            .context
            .lock()
            .map_err(|_| "Fixture context poisoned")? = Some(ProviderContext {
            account_id: account(),
            generation: 7,
            endpoint: endpoint.clone(),
        });
        let (stop, receive) = oneshot::channel();
        let job = tokio::spawn(server.run_until(async move {
            let _ = receive.await;
        }));
        Ok(Self {
            directory,
            endpoint,
            peer,
            stop: Some(stop),
            job: Some(job),
        })
    }
    fn context(&self) -> ProviderContext {
        ProviderContext {
            account_id: account(),
            generation: 7,
            endpoint: self.endpoint.clone(),
        }
    }
    async fn close(&mut self) -> Result<(), String> {
        self.peer.send_release.send_replace(true);
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(job) = self.job.as_mut() {
            let result = job.await;
            self.job.take();
            result
                .map_err(|_| "Fixture SDK worker panicked")?
                .map_err(|e| e.to_string())?;
        }
        if self.directory.exists() {
            std::fs::remove_dir_all(&self.directory).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        // Fallback only; normal tests await close and assert the actual join.
        self.peer.send_release.send_replace(true);
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

struct MediaState {
    host_mode: AtomicBool,
    host_started: AtomicBool,
    host_stop_seen: AtomicBool,
    host_gate: watch::Sender<bool>,
    created: AtomicUsize,
    dropped: AtomicUsize,
    pause_entered: AtomicBool,
    pause_received: AtomicBool,
    stop_entered: AtomicBool,
    stop_received: AtomicBool,
    require_pause_ack: AtomicBool,
    require_stop_ack: AtomicBool,
    send_packet_on_keyframe: AtomicBool,
    stop_gate: watch::Sender<bool>,
    teardown: watch::Sender<bool>,
}
impl MediaState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            host_mode: AtomicBool::new(false),
            host_started: AtomicBool::new(false),
            host_stop_seen: AtomicBool::new(false),
            host_gate: watch::channel(false).0,
            created: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
            pause_entered: AtomicBool::new(false),
            pause_received: AtomicBool::new(false),
            stop_entered: AtomicBool::new(false),
            stop_received: AtomicBool::new(false),
            require_pause_ack: AtomicBool::new(false),
            require_stop_ack: AtomicBool::new(false),
            send_packet_on_keyframe: AtomicBool::new(false),
            stop_gate: watch::channel(true).0,
            teardown: watch::channel(false).0,
        })
    }
    fn teardown(&self) {
        // This path never sets either ACK observation flag.
        self.teardown.send_replace(true);
        self.stop_gate.send_replace(true);
        self.host_gate.send_replace(true);
    }
}
struct Backend(Arc<MediaState>);
impl MediaBackend for Backend {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            can_host: self.0.host_mode.load(AtomicOrdering::SeqCst),
            can_control: false,
            uses_system_picker: self.0.host_mode.load(AtomicOrdering::SeqCst),
            unavailable_reason: None,
        }
    }
    fn start_host(
        &self,
        context: StartContext,
    ) -> BoxFuture<'static, Result<StartedHost, StartFailure>> {
        let state = self.0.clone();
        Box::pin(async move {
            let io = context
                .provider_route
                .ok_or_else(|| StartFailure::from("Host relay IO missing".to_owned()))?;
            let mut stop = context.stop;
            let mut gate = state.host_gate.subscribe();
            state.host_started.store(true, AtomicOrdering::SeqCst);
            loop {
                if *stop.borrow_and_update() {
                    state.host_stop_seen.store(true, AtomicOrdering::SeqCst);
                    break;
                }
                if *gate.borrow_and_update() {
                    break;
                }
                tokio::select! {
                    changed = stop.changed() => if changed.is_err() { break; },
                    changed = gate.changed() => if changed.is_err() { break; },
                }
            }
            state.created.fetch_add(1, AtomicOrdering::SeqCst);
            Err(StartFailure {
                message: "Controlled relay source-selection failure".into(),
                cleanup: Some(Box::new(Media {
                    state,
                    io: Some(io),
                    events: VecDeque::new(),
                })),
            })
        })
    }
    fn start_viewer(
        &self,
        context: StartContext,
        _offer: Description,
        _format: VideoFormat,
        _control_permitted: bool,
    ) -> BoxFuture<'static, Result<StartedViewer, StartFailure>> {
        let state = self.0.clone();
        Box::pin(async move {
            let io = context.provider_route.ok_or_else(|| {
                StartFailure::from("Provider route IO was not handed to media".to_owned())
            })?;
            state.created.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(StartedViewer {
                media: Box::new(Media {
                    state,
                    io: Some(io),
                    events: VecDeque::from([MediaEvent::Connected, MediaEvent::ControlReady(true)]),
                }),
                answer: Description {
                    sdp: "v=0\r\nfixture-provider-answer\r\n".into(),
                    candidates: vec![
                        "127.0.0.1:9"
                            .parse()
                            .map_err(|_| StartFailure::from("Fixture address".to_owned()))?,
                    ],
                },
            })
        })
    }
}
struct Media {
    state: Arc<MediaState>,
    io: Option<ProviderDatagramIo>,
    events: VecDeque<MediaEvent>,
}
impl Media {
    async fn receive_ack(&mut self, expected: &[u8]) -> Result<(), String> {
        let mut teardown = self.state.teardown.subscribe();
        let io = self.io.as_mut().ok_or("Fixture media already closed")?;
        tokio::select! {
            biased;
            _ = async {
                while !*teardown.borrow_and_update() {
                    if teardown.changed().await.is_err() { break; }
                }
            } => Err("Fixture-only teardown released the media wait".into()),
            packet = io.inbound.recv() => match packet {
                Some(packet) if packet == expected => Ok(()),
                Some(_) => Err("An unrelated fixture packet reached media".into()),
                None => Err("Fixture media ingress closed before its ACK".into()),
            },
        }
    }
}
impl Drop for Media {
    fn drop(&mut self) {
        self.state.dropped.fetch_add(1, AtomicOrdering::SeqCst);
    }
}
impl LiveMedia for Media {
    fn next_event(&mut self) -> BoxFuture<'_, Result<MediaEvent, String>> {
        Box::pin(async move {
            match self.events.pop_front() {
                Some(event) => Ok(event),
                None => std::future::pending().await,
            }
        })
    }
    fn apply_answer(&mut self, _answer: Description) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn try_input(&mut self, _payload: Vec<u8>) -> InputAdmission {
        InputAdmission::Accepted
    }
    fn request_keyframe(&mut self) -> Result<(), String> {
        if self
            .state
            .send_packet_on_keyframe
            .swap(false, AtomicOrdering::SeqCst)
        {
            self.io
                .as_ref()
                .ok_or("Fixture media already closed")?
                .outbound
                .try_send(BLOCKED_SEND.to_vec())
                .map_err(|_| "Fixture Provider packet was not admitted".to_owned())?;
        }
        Ok(())
    }
    fn resume_control(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn pause_control(&mut self) -> BoxFuture<'_, Result<InputReleaseReport, String>> {
        Box::pin(async move {
            if !self
                .state
                .require_pause_ack
                .swap(false, AtomicOrdering::SeqCst)
            {
                return Ok(InputReleaseReport::default());
            }
            self.state.pause_entered.store(true, AtomicOrdering::SeqCst);
            self.receive_ack(PAUSE_ACK).await?;
            self.state
                .pause_received
                .store(true, AtomicOrdering::SeqCst);
            Ok(InputReleaseReport {
                released_keys: 1,
                ..Default::default()
            })
        })
    }
    fn stop(&mut self) -> BoxFuture<'_, ShutdownReport> {
        Box::pin(async move {
            self.state.stop_entered.store(true, AtomicOrdering::SeqCst);
            let mut errors = Vec::new();
            if self
                .state
                .require_stop_ack
                .swap(false, AtomicOrdering::SeqCst)
            {
                match self.receive_ack(STOP_ACK).await {
                    Ok(()) => self.state.stop_received.store(true, AtomicOrdering::SeqCst),
                    Err(error) => errors.push(error),
                }
            }
            let mut gate = self.state.stop_gate.subscribe();
            while !*gate.borrow_and_update() {
                if gate.changed().await.is_err() {
                    break;
                }
            }
            self.io.take();
            ShutdownReport {
                joined: true,
                input_release: Some(InputReleaseReport {
                    released_keys: usize::from(errors.is_empty()),
                    errors: errors.clone(),
                    ..Default::default()
                }),
                errors,
                ..Default::default()
            }
        })
    }
}

async fn open(state: Arc<MediaState>) -> Result<(Fixture, WorkspaceOwner), String> {
    let mut fixture = Fixture::new().await?;
    match WorkspaceController::attach(fixture.context(), Arc::new(Backend(state))).await {
        Ok(owner) => Ok((fixture, owner)),
        Err(error) => {
            fixture.close().await?;
            Err(error)
        }
    }
}
async fn connect(controller: &WorkspaceController, state: &MediaState) -> Result<(), String> {
    controller
        .request_view_target_via(
            Target::account_device(remote_account(), REMOTE_DEVICE),
            true,
            SelectedRoute::ProviderRelay,
        )
        .await?;
    until(
        || {
            state.created.load(AtomicOrdering::SeqCst) == 1
                && controller
                    .snapshot()
                    .session
                    .as_ref()
                    .is_some_and(|s| s.status == "awaiting_frame" && s.control_ready)
        },
        "Controller did not start its accepted Provider-route viewer",
    )
    .await
}
async fn join_command(
    job: &mut Option<JoinHandle<Result<(), String>>>,
) -> Result<Result<(), String>, String> {
    let result = job.as_mut().ok_or("Fixture command owner missing")?.await;
    job.take();
    result.map_err(|_| "Fixture command task panicked".into())
}
async fn must_still_be_pending(
    job: &mut Option<JoinHandle<Result<(), String>>>,
    message: &str,
) -> Result<(), String> {
    match tokio::time::timeout(
        Duration::from_millis(50),
        job.as_mut().ok_or("Fixture command owner missing")?,
    )
    .await
    {
        Err(_) => Ok(()),
        Ok(result) => {
            // A completed JoinHandle must not be polled again by teardown.
            job.take();
            let _command_result = result.map_err(|_| "Fixture command task panicked")?;
            Err(message.into())
        }
    }
}
async fn close_all(
    fixture: &mut Fixture,
    owner: &mut WorkspaceOwner,
    state: &MediaState,
    stop: &mut Option<JoinHandle<Result<(), String>>>,
    replacement: &mut Option<JoinHandle<Result<(), String>>>,
) -> Result<(), String> {
    state.teardown();
    fixture.peer.send_release.send_replace(true);
    // Close admission before draining any pending replacement command.
    owner
        .controller()
        .shared
        .closing
        .store(true, Ordering::Release);
    let mut errors = Vec::new();
    if stop.is_some()
        && let Err(error) = join_command(stop).await
    {
        errors.push(error);
    }
    if replacement.is_some()
        && let Err(error) = join_command(replacement).await
    {
        errors.push(error);
    }
    let mut report = owner.shutdown().await;
    if report.is_err() {
        report = owner.shutdown().await;
    }
    let joined = report.as_ref().is_ok_and(|r| r.joined);
    if joined {
        // The SDK listener stays live here so an erroneous replay can reach the
        // fixture's request counters. All original controller jobs already joined.
        let stops_before = fixture.peer.own_stops.load(AtomicOrdering::SeqCst);
        let closes_before = fixture.peer.closes.load(AtomicOrdering::SeqCst);
        let repeated = owner.shutdown().await;
        if !repeated.as_ref().is_ok_and(|r| r.joined) {
            errors.push("Repeated local shutdown lost its already-joined result".into());
        }
        if fixture.peer.own_stops.load(AtomicOrdering::SeqCst) != stops_before
            || fixture.peer.closes.load(AtomicOrdering::SeqCst) != closes_before
        {
            errors.push("Repeated shutdown replayed a Provider Stop or CloseSession".into());
        }
    }
    if let Err(error) = fixture.close().await {
        errors.push(error);
    }
    ensure(
        joined,
        "Controller did not join its owned workers during fixture teardown",
    )?;
    ensure(
        errors.is_empty(),
        &format!("Fixture cleanup failed: {errors:?}"),
    )?;
    ensure(
        fixture
            .peer
            .errors
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty(),
        "Owned SDK fixture rejected an unexpected request",
    )?;
    ensure(
        state.created.load(AtomicOrdering::SeqCst) == state.dropped.load(AtomicOrdering::SeqCst),
        "Fixture media owner was retained after a reported joined shutdown",
    )
}

#[tokio::test]
async fn provider_ingress_reaches_pause_behind_a_full_actor_queue() {
    let state = MediaState::new();
    let (mut fixture, mut owner) = open(state.clone()).await.expect("fixture attach");
    let controller = owner.controller();
    let mut stop = None;
    let mut replacement = None;
    let result: Result<(), String> = async {
        connect(&controller, &state).await?;
        state.require_pause_ack.store(true, AtomicOrdering::SeqCst);
        controller.pause_control()?;
        until(
            || state.pause_entered.load(AtomicOrdering::SeqCst),
            "Actor did not enter media.pause",
        )
        .await?;
        let last = fixture.peer.ignored_backlog(80);
        // Wait for a later WaitEvents request whose cursor passed all 80 records.
        // Actor cannot drain its 64-slot event queue while media.pause is awaiting.
        // This fails if read_events blocks on send, even after pre-scanning one page.
        until(
            || fixture.peer.read_through.load(AtomicOrdering::SeqCst) >= last,
            "Event reader stopped polling when the actor event queue filled",
        )
        .await?;
        fixture.peer.packet(b"wrong-session-pause-ack", false)?;
        fixture.peer.packet(PAUSE_ACK, true)?;
        until(
            || state.pause_received.load(AtomicOrdering::SeqCst),
            "Accepted Provider ACK did not reach media while actor awaited pause",
        )
        .await?;
        until(
            || {
                controller
                    .snapshot()
                    .release_report
                    .as_ref()
                    .is_some_and(|r| r.released_keys == 1)
            },
            "Controller did not retain the actual media pause release result",
        )
        .await?;
        ensure(
            state.created.load(AtomicOrdering::SeqCst) == 1,
            "Pause started a replacement media session",
        )
    }
    .await;
    let cleanup = close_all(
        &mut fixture,
        &mut owner,
        &state,
        &mut stop,
        &mut replacement,
    )
    .await;
    assert!(
        cleanup.is_ok(),
        "actor result: {result:?}; cleanup: {cleanup:?}"
    );
    assert!(result.is_ok(), "{result:?}");
}

#[tokio::test]
async fn crossed_provider_stop_replies_wait_for_media_and_route_joins() {
    let state = MediaState::new();
    let (mut fixture, mut owner) = open(state.clone()).await.expect("fixture attach");
    let controller = owner.controller();
    let mut stop = None;
    let mut replacement = None;
    let result: Result<(), String> = async {
        connect(&controller, &state).await?;
        let before_stale_stop = controller.snapshot();
        fixture.peer.stale_peer_stop_then_barrier()?;
        until(
            || fixture.peer.stale_stop_barrier.load(AtomicOrdering::SeqCst),
            "Actor did not consume the stale Stop and its following signaling barrier",
        )
        .await?;
        let after_stale_stop = controller.snapshot();
        ensure(
            !state.stop_entered.load(AtomicOrdering::SeqCst)
                && state.dropped.load(AtomicOrdering::SeqCst) == 0
                && after_stale_stop.session.is_some(),
            "A Stop with a stale generation closed the current accepted session",
        )?;
        ensure(
            after_stale_stop.phase == before_stale_stop.phase
                && after_stale_stop.error == before_stale_stop.error,
            "A Stop with a stale generation changed the current session's UI phase or error",
        )?;
        state.require_stop_ack.store(true, AtomicOrdering::SeqCst);
        state.stop_gate.send_replace(false);
        let command = controller.clone();
        stop = Some(tokio::spawn(async move { command.stop_session().await }));
        until(
            || state.stop_entered.load(AtomicOrdering::SeqCst),
            "Actor did not enter media.stop",
        )
        .await?;
        let last = fixture.peer.ignored_backlog(80);
        until(
            || fixture.peer.read_through.load(AtomicOrdering::SeqCst) >= last,
            "Event reader blocked before crossed peer Stop",
        )
        .await?;
        fixture.peer.early_peer_stop()?;
        fixture.peer.packet(b"wrong-session-stop-ack", false)?;
        fixture.peer.packet(STOP_ACK, true)?;
        until(
            || state.stop_received.load(AtomicOrdering::SeqCst),
            "Media stop ACK did not pass the waiting actor",
        )
        .await?;
        ensure(
            fixture
                .peer
                .own_replies
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty(),
            "Controller reported joined before its media owner finished",
        )?;
        ensure(
            fixture.peer.closes.load(AtomicOrdering::SeqCst) == 0,
            "Provider route closed before media finished receiving its release ACK",
        )?;
        must_still_be_pending(
            &mut stop,
            "Stop returned while the owned media cleanup gate was closed",
        )
        .await?;
        ensure(
            fixture
                .peer
                .own_replies
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
                && fixture.peer.closes.load(AtomicOrdering::SeqCst) == 0,
            "Provider close or positive peer reply escaped the held media cleanup gate",
        )?;
        state.stop_gate.send_replace(true);
        join_command(&mut stop).await??;
        let report = controller
            .snapshot()
            .route_report
            .ok_or("Controller did not retain its route report")?;
        ensure(
            report.local_joined
                && report.provider_close_acknowledged
                && report.peer_stop_acknowledged
                && report.peer_joined
                && report.peer_input_released
                && !report.cleanup_pending,
            "Crossed Provider stop did not retain both peers' exact completion scope",
        )?;
        let replies = fixture
            .peer
            .own_replies
            .lock()
            .map_err(|_| "Fixture replies poisoned")?;
        ensure(
            replies.len() == 1 && replies[0].joined && replies[0].input_released,
            "Crossed peer Stop did not get exactly one post-join release acknowledgement",
        )?;
        ensure(
            fixture.peer.own_stops.load(AtomicOrdering::SeqCst) == 1
                && fixture.peer.closes.load(AtomicOrdering::SeqCst) == 1,
            "Controller replayed its Provider Stop or local CloseSession",
        )
    }
    .await;
    let cleanup = close_all(
        &mut fixture,
        &mut owner,
        &state,
        &mut stop,
        &mut replacement,
    )
    .await;
    assert!(
        cleanup.is_ok(),
        "actor result: {result:?}; cleanup: {cleanup:?}"
    );
    assert!(result.is_ok(), "{result:?}");
}

#[tokio::test]
async fn missing_peer_stop_ack_preserves_local_join_and_remote_uncertainty() {
    let state = MediaState::new();
    let (mut fixture, mut owner) = open(state.clone()).await.expect("fixture attach");
    let controller = owner.controller();
    let mut stop = None;
    let mut replacement = None;
    let result: Result<(), String> = async {
        connect(&controller, &state).await?;
        fixture
            .peer
            .acknowledge_stop
            .store(false, AtomicOrdering::SeqCst);
        state
            .send_packet_on_keyframe
            .store(true, AtomicOrdering::SeqCst);
        controller.request_keyframe()?;
        until(
            || {
                fixture
                    .peer
                    .blocked_send_started
                    .load(AtomicOrdering::SeqCst)
            },
            "Fixture Provider sender never reached its retained in-flight request",
        )
        .await?;
        let command = controller.clone();
        stop = Some(tokio::spawn(async move { command.stop_session().await }));
        until(
            || state.stop_entered.load(AtomicOrdering::SeqCst),
            "Actor did not stop media before joining its in-flight Provider send",
        )
        .await?;
        let command = controller.clone();
        replacement = Some(tokio::spawn(async move {
            command
                .request_view_target_via(
                    Target::account_device(remote_account(), REMOTE_DEVICE),
                    true,
                    SelectedRoute::ProviderRelay,
                )
                .await
        }));
        until(
            || controller.commands.capacity() < COMMAND_CAPACITY,
            "Replacement request was not queued behind the pending Stop",
        )
        .await?;
        must_still_be_pending(
            &mut stop,
            "Stop returned before its owned Provider send joined",
        )
        .await?;
        ensure(
            state.created.load(AtomicOrdering::SeqCst) == 1
                && fixture.peer.probes.load(AtomicOrdering::SeqCst) == 1,
            "Controller admitted replacement streaming while its old route sender was live",
        )?;
        // Stop future and replacement remain owned. Close future admission so the
        // queued command cannot establish an unrelated second fixture session.
        controller.shared.closing.store(true, Ordering::Release);
        fixture.peer.send_release.send_replace(true);
        let stopped = join_command(&mut stop).await?;
        let _replacement_result = join_command(&mut replacement).await?;
        let snapshot = controller.snapshot();
        let report = snapshot
            .route_report
            .ok_or("Missing peer ACK discarded the scoped route report")?;
        ensure(
            fixture
                .peer
                .blocked_send_finished
                .load(AtomicOrdering::SeqCst)
                && report.local_joined
                && report.provider_close_acknowledged,
            "Missing remote ACK was confused with an unjoined local Provider sender",
        )?;
        ensure(
            !report.peer_stop_acknowledged
                && !report.peer_joined
                && !report.peer_input_released
                && report.cleanup_pending
                && !report.errors.is_empty(),
            "Local Provider response incorrectly qualified remote stop/input release",
        )?;
        ensure(
            stopped.is_err() || snapshot.error.is_some(),
            "Missing peer acknowledgement was hidden from the controller caller and UI",
        )?;
        ensure(
            fixture.peer.own_stops.load(AtomicOrdering::SeqCst) == 1,
            "Controller blindly retried its uncertain peer Stop",
        )?;
        ensure(
            state.created.load(AtomicOrdering::SeqCst) == 1,
            "Queued replacement bypassed the retiring controller's admission gate",
        )
    }
    .await;
    let cleanup = close_all(
        &mut fixture,
        &mut owner,
        &state,
        &mut stop,
        &mut replacement,
    )
    .await;
    assert!(
        cleanup.is_ok(),
        "actor result: {result:?}; cleanup: {cleanup:?}"
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        fixture.peer.own_stops.load(AtomicOrdering::SeqCst),
        1,
        "Repeated shutdown replayed an uncertain peer Stop"
    );
    assert_eq!(
        fixture.peer.closes.load(AtomicOrdering::SeqCst),
        1,
        "Repeated shutdown replayed an already-acknowledged local Provider close"
    );
}

#[derive(Clone, Copy)]
enum ConsentWaitEnd {
    Offer,
    LocalStop,
    RemoteStop,
    SetupTimeout,
    LateReady,
    Preconsent,
}

async fn age_relay_request(
    controller: &WorkspaceController,
    event: Option<Event>,
) -> Result<(), String> {
    let (reply, result) = oneshot::channel();
    controller
        .commands
        .send(Command::AgeRequestForTest(
            NEGOTIATION_TTL + Duration::from_secs(1),
            event,
            reply,
        ))
        .await
        .map_err(|_| "Actor closed before relay age command")?;
    let present = tokio::time::timeout(Duration::from_secs(12), result)
        .await
        .map_err(|_| "Relay age command timed out")?
        .map_err(|_| "Relay age command lost its reply")?;
    ensure(
        present,
        "Relay request disappeared before deadline observation",
    )
}

async fn relay_consent_wait(incoming_share: bool, end: ConsentWaitEnd) -> Result<(), String> {
    let state = MediaState::new();
    let (mut fixture, mut owner) = open(state.clone()).await?;
    fixture.peer.hold_offer.store(true, AtomicOrdering::SeqCst);
    fixture.peer.hold_ready.store(
        matches!(
            end,
            ConsentWaitEnd::SetupTimeout | ConsentWaitEnd::LateReady
        ),
        AtomicOrdering::SeqCst,
    );
    fixture.peer.hold_acceptance.store(
        matches!(end, ConsentWaitEnd::Preconsent),
        AtomicOrdering::SeqCst,
    );
    let controller = owner.controller();
    let outcome: Result<(), String> = async {
        if incoming_share {
            controller.refresh_hosts().await?;
            until(
                || !controller.snapshot().peers.is_empty(),
                "Missing discovered relay peer",
            )
            .await?;
            let id = fixture.peer.incoming_share()?;
            until(
                || {
                    controller
                        .snapshot()
                        .incoming
                        .iter()
                        .any(|item| item.id == id)
                },
                "Incoming relay Share was not confirmed",
            )
            .await?;
            controller.accept(&id, false).await?;
        } else {
            controller
                .request_view_target_via(
                    Target::account_device(remote_account(), REMOTE_DEVICE),
                    false,
                    SelectedRoute::ProviderRelay,
                )
                .await?;
        }
        if matches!(end, ConsentWaitEnd::Preconsent) {
            until(
                || fixture.peer.confirmation_seen.load(AtomicOrdering::SeqCst),
                "Relay confirmation was not received",
            )
            .await?;
        } else {
            until(
                || fixture.peer.ready_barrier.load(AtomicOrdering::SeqCst),
                "Actor did not process readiness barrier",
            )
            .await?;
        }
        ensure(
            state.created.load(AtomicOrdering::SeqCst) == 0,
            "Media started before source selection",
        )?;
        let request = fixture.peer.current()?;
        let late_ready = if matches!(end, ConsentWaitEnd::LateReady) {
            let binding = fixture.peer.binding(&request)?;
            Some(Event::Message {
                from: remote_account(),
                target: Target::account_device(account(), LOCAL_DEVICE),
                protocol: signaling::PROTOCOL.into(),
                payload: signaling::encode(&Envelope {
                    version: 1,
                    from_instance: remote_instance(),
                    to_instance: Some(request.destination.clone()),
                    device_id: REMOTE_DEVICE.into(),
                    body: Signal::ProviderRoute {
                        signal: ProviderRouteSignal::Ready {
                            stream_id: request.id.clone(),
                            generation: request.generation,
                            provider_session_id: binding.provider_session_id,
                            nonce: binding.route_nonce,
                        },
                    },
                })?,
            })
        } else {
            None
        };
        age_relay_request(&controller, late_ready).await?;
        if matches!(
            end,
            ConsentWaitEnd::SetupTimeout | ConsentWaitEnd::LateReady | ConsentWaitEnd::Preconsent
        ) {
            let snapshot = controller.snapshot();
            let expected = if matches!(end, ConsentWaitEnd::Preconsent) {
                "request expired"
            } else {
                "relay negotiation timed out"
            };
            ensure(
                snapshot
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains(expected)),
                "Unready relay or preconsent deadline was lost",
            )?;
            ensure(
                state.created.load(AtomicOrdering::SeqCst) == 0,
                "Expired route started media",
            )?;
            if !matches!(end, ConsentWaitEnd::Preconsent) {
                ensure(
                    snapshot.route_report.is_some_and(|report| {
                        report.local_joined && report.provider_close_acknowledged
                    }),
                    "Expired relay did not close its exact session",
                )?;
            }
        } else {
            ensure(
                controller.snapshot().error.is_none(),
                "Ready relay expired during host source selection",
            )?;
            match end {
                ConsentWaitEnd::Offer => {
                    fixture.peer.offer(&request)?;
                    until(
                        || state.created.load(AtomicOrdering::SeqCst) == 1,
                        "Offer after source selection did not start the ready relay viewer",
                    )
                    .await?;
                    controller.stop_session().await?;
                }
                ConsentWaitEnd::LocalStop => controller.stop_session().await?,
                ConsentWaitEnd::RemoteStop => {
                    fixture
                        .peer
                        .signal(request.destination, Signal::Stop { id: request.id })?;
                    until(
                        || controller.snapshot().phase == "ended",
                        "Remote Stop did not close ready waiting viewer",
                    )
                    .await?;
                    ensure(
                        fixture.peer.stream_stops.load(AtomicOrdering::SeqCst) == 0,
                        "Remote Stop caused a terminal Stop echo",
                    )?;
                }
                _ => unreachable!(),
            }
            ensure(
                controller.snapshot().route_report.is_some_and(|report| {
                    report.local_joined && report.provider_close_acknowledged
                }),
                "Ready waiting relay did not close its exact session",
            )?;
            ensure(
                state.created.load(AtomicOrdering::SeqCst)
                    == state.dropped.load(AtomicOrdering::SeqCst),
                "Fixture media did not close",
            )?;
        }
        Ok(())
    }
    .await;
    let cleanup = close_all(&mut fixture, &mut owner, &state, &mut None, &mut None).await;
    outcome.and(cleanup)
}

#[tokio::test]
async fn ready_relay_view_waits_for_source_then_accepts_offer() {
    relay_consent_wait(false, ConsentWaitEnd::Offer)
        .await
        .expect("owned relay View source wait");
}
#[tokio::test]
async fn ready_relay_incoming_share_waits_for_source_then_accepts_offer() {
    relay_consent_wait(true, ConsentWaitEnd::Offer)
        .await
        .expect("owned relay Share source wait");
}
#[tokio::test]
async fn ready_relay_source_wait_can_be_stopped_locally() {
    relay_consent_wait(false, ConsentWaitEnd::LocalStop)
        .await
        .expect("owned relay source-wait Stop");
}
#[tokio::test]
async fn ready_relay_source_wait_remote_stop_does_not_echo() {
    relay_consent_wait(false, ConsentWaitEnd::RemoteStop)
        .await
        .expect("owned relay source-wait remote Stop");
}
#[tokio::test]
async fn incomplete_relay_setup_still_expires() {
    relay_consent_wait(false, ConsentWaitEnd::SetupTimeout)
        .await
        .expect("owned unready relay expiry");
}
#[tokio::test]
async fn late_relay_ready_before_tick_cannot_revive_expired_setup() {
    relay_consent_wait(false, ConsentWaitEnd::LateReady)
        .await
        .expect("owned late relay Ready");
}
#[tokio::test]
async fn relay_request_without_consent_still_expires() {
    relay_consent_wait(false, ConsentWaitEnd::Preconsent)
        .await
        .expect("owned relay preconsent expiry");
}

async fn relay_host_source_wait(remote_stop: bool) -> Result<(), String> {
    let state = MediaState::new();
    state.host_mode.store(true, AtomicOrdering::SeqCst);
    let (mut fixture, mut owner) = open(state.clone()).await?;
    let controller = owner.controller();
    let outcome: Result<(), String> = async {
        controller.refresh_hosts().await?;
        until(
            || !controller.snapshot().peers.is_empty(),
            "Missing host-side relay fixture peer",
        )
        .await?;
        let peer = controller
            .snapshot()
            .peers
            .into_iter()
            .next()
            .ok_or("Missing host peer")?;
        controller
            .request_share_source_via(&peer.id, false, None, SelectedRoute::ProviderRelay)
            .await?;
        until(
            || state.host_started.load(AtomicOrdering::SeqCst),
            "Relay host did not enter source selection",
        )
        .await?;
        age_relay_request(&controller, None).await?;
        ensure(
            controller.snapshot().error.is_none(),
            "Ready relay host source selection expired",
        )?;
        if remote_stop {
            let request = fixture.peer.current()?;
            fixture
                .peer
                .signal(request.destination, Signal::Stop { id: request.id })?;
            until(
                || controller.snapshot().phase == "ended",
                "Remote Stop did not cancel relay source selection",
            )
            .await?;
            ensure(
                state.host_stop_seen.load(AtomicOrdering::SeqCst),
                "Relay source selection did not observe cancellation",
            )?;
            ensure(
                fixture.peer.stream_stops.load(AtomicOrdering::SeqCst) == 0,
                "Remote Stop caused an extra terminal notification",
            )?;
        } else {
            state.host_gate.send_replace(true);
            until(
                || fixture.peer.stream_stops.load(AtomicOrdering::SeqCst) == 1,
                "Relay host failure did not notify waiting viewer",
            )
            .await?;
            until(
                || {
                    controller
                        .snapshot()
                        .route_report
                        .is_some_and(|report| report.local_joined)
                },
                "Relay failure did not complete local route cleanup",
            )
            .await?;
            ensure(
                controller.snapshot().error.as_deref().is_some_and(|error| {
                    error.contains("Controlled relay source-selection failure")
                }),
                "Relay host error was lost",
            )?;
        }
        ensure(
            state.created.load(AtomicOrdering::SeqCst) == 1
                && state.dropped.load(AtomicOrdering::SeqCst) == 1,
            "Relay host failed-start cleanup was not joined",
        )?;
        ensure(
            fixture.peer.closes.load(AtomicOrdering::SeqCst) == 1,
            "Relay host did not close its exact Provider session once",
        )?;
        Ok(())
    }
    .await;
    let cleanup = close_all(&mut fixture, &mut owner, &state, &mut None, &mut None).await;
    outcome.and(cleanup)
}
#[tokio::test]
async fn relay_host_source_failure_notifies_waiting_viewer() {
    relay_host_source_wait(false)
        .await
        .expect("owned relay host source failure");
}
#[tokio::test]
async fn remote_stop_during_relay_source_selection_does_not_notify_again() {
    relay_host_source_wait(true)
        .await
        .expect("owned relay host source cancellation");
}
