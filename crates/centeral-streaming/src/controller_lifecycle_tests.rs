//! Owned IPC/controller tests. Media and platform operations are fixtures;
//! these do not qualify native capture, codecs, compositor input, or latency.
use super::*;
use crate::backend::{BoxFuture, CaptureKind};
use centeral_sdk::protocol::{
    AccountRecord, AppRecord, ConnectionPolicy, DeviceRecord, EventRecord, Request as SdkRequest,
    Response,
};
use centeral_sdk::{Endpoint, Handler, Server};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

fn fixture_description() -> Description {
    Description {
        sdp: "v=0\r\nfixture-media-backend-only\r\n".into(),
        candidates: vec!["127.0.0.1:9".parse().expect("fixture address")],
    }
}

fn fixture_format() -> VideoFormat {
    VideoFormat {
        width: 640,
        height: 480,
        fps: 30,
        sps_annex_b: vec![0, 0, 0, 1, 0x67, 0x42, 0, 0x1e],
        pps_annex_b: vec![0, 0, 0, 1, 0x68],
    }
}

fn account() -> String {
    "a".repeat(64)
}
fn remote_account() -> String {
    "b".repeat(64)
}
fn remote_instance() -> String {
    "c".repeat(64)
}
const LOCAL_DEVICE: &str = "controller-fixture-local";
const REMOTE_DEVICE: &str = "controller-fixture-remote";

fn ensure(condition: bool, message: &str) -> Result<(), String> {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

async fn wait_for(mut condition: impl FnMut() -> bool, message: &str) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        if condition() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(message.into());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[derive(Default)]
struct PeerState {
    connected: AtomicBool,
    people_reads: AtomicUsize,
    available_replies: AtomicUsize,
    fresh_available_seen: AtomicBool,
    terminal_event_error: AtomicBool,
    terminal_event_errors: AtomicUsize,
    events: Mutex<Vec<EventRecord>>,
    pending: Mutex<Option<(String, bool, bool)>>,
    hold_offer: AtomicBool,
    hold_acceptance: AtomicBool,
    acceptance_withheld: AtomicBool,
    reject_offer: AtomicBool,
    reject_stop: AtomicBool,
    stops_received: AtomicUsize,
    local_instance: Mutex<Option<String>>,
    held_offer: Mutex<Option<(String, String, bool)>>,
}

impl PeerState {
    fn new() -> Self {
        Self {
            connected: AtomicBool::new(true),
            ..Self::default()
        }
    }

    fn queue(&self, destination: String, body: Signal) -> Result<(), String> {
        let envelope = Envelope {
            version: 1,
            from_instance: remote_instance(),
            to_instance: Some(destination),
            device_id: REMOTE_DEVICE.into(),
            body,
        };
        let payload = signaling::encode(&envelope)?;
        let mut events = self.events.lock().map_err(|_| "Fixture events poisoned")?;
        let sequence = events.len() as u64 + 1;
        events.push(EventRecord {
            sequence,
            created_at: 0,
            event: Event::Message {
                from: remote_account(),
                target: Target::AccountDevice {
                    public_key: account(),
                    device_id: LOCAL_DEVICE.into(),
                },
                protocol: signaling::PROTOCOL.into(),
                payload,
            },
        });
        Ok(())
    }

    fn receive(&self, target: &Target, payload: &[u8]) -> Result<(), String> {
        let envelope = signaling::decode(payload)?;
        *self
            .local_instance
            .lock()
            .map_err(|_| "Fixture instance poisoned")? = Some(envelope.from_instance.clone());
        let discovery = matches!(&envelope.body, Signal::Discover { .. });
        let target_matches = match target {
            Target::Account { public_key } => discovery && *public_key == remote_account(),
            Target::AccountDevice {
                public_key,
                device_id,
            } => *public_key == remote_account() && device_id == REMOTE_DEVICE,
            _ => false,
        };
        ensure(
            target_matches,
            "Fixture signaling lost the selected remote device",
        )?;
        match envelope.body {
            Signal::Available { nonce, .. } => {
                self.available_replies.fetch_add(1, AtomicOrdering::SeqCst);
                if nonce == "1".repeat(64) {
                    self.fresh_available_seen
                        .store(true, AtomicOrdering::SeqCst);
                }
                Ok(())
            }
            Signal::Discover { nonce } => self.queue(
                envelope.from_instance,
                Signal::Available {
                    nonce,
                    capabilities: Capabilities {
                        can_host: true,
                        can_control: true,
                        uses_system_picker: true,
                        unavailable_reason: None,
                    },
                    name: "Owned fixture desktop".into(),
                },
            ),
            Signal::Probe {
                id,
                sharing,
                want_control,
                ..
            } => {
                *self
                    .pending
                    .lock()
                    .map_err(|_| "Fixture request poisoned")? =
                    Some((id.clone(), sharing, want_control));
                self.queue(
                    envelope.from_instance,
                    Signal::Challenge {
                        id,
                        nonce: "d".repeat(64),
                    },
                )
            }
            Signal::Confirm { id, nonce } => {
                ensure(nonce == "d".repeat(64), "Fixture challenge was not echoed")?;
                let pending = self
                    .pending
                    .lock()
                    .map_err(|_| "Fixture request poisoned")?
                    .clone()
                    .ok_or("Fixture has no pending request")?;
                ensure(pending.0 == id, "Fixture request identity changed")?;
                if self.hold_acceptance.load(AtomicOrdering::SeqCst) {
                    self.acceptance_withheld.store(true, AtomicOrdering::SeqCst);
                    return Ok(());
                }
                self.queue(
                    envelope.from_instance.clone(),
                    Signal::Accepted {
                        id: id.clone(),
                        allow_control: pending.2,
                    },
                )?;
                if !pending.1 {
                    if self.hold_offer.load(AtomicOrdering::SeqCst) {
                        *self
                            .held_offer
                            .lock()
                            .map_err(|_| "Fixture offer poisoned")? =
                            Some((envelope.from_instance, id, pending.2));
                    } else {
                        self.offer(envelope.from_instance, id, pending.2)?;
                    }
                }
                Ok(())
            }
            Signal::Challenge { id, nonce } => {
                self.queue(envelope.from_instance, Signal::Confirm { id, nonce })
            }
            Signal::Accepted { .. } | Signal::Answer { .. } | Signal::Declined { .. } => Ok(()),
            Signal::Offer { .. } => ensure(
                !self.reject_offer.load(AtomicOrdering::SeqCst),
                "Controlled offer rejection",
            ),
            Signal::Stop { .. } => {
                self.stops_received.fetch_add(1, AtomicOrdering::SeqCst);
                ensure(
                    !self.reject_stop.load(AtomicOrdering::SeqCst),
                    "Controlled Stop rejection",
                )
            }
            _ => Err("Unexpected fixture signaling step".into()),
        }
    }

    fn offer(&self, destination: String, id: String, control: bool) -> Result<(), String> {
        self.queue(
            destination,
            Signal::Offer {
                id,
                description: fixture_description(),
                format: fixture_format(),
                control_permitted: control,
                control_capabilities: ControlCapabilities {
                    committed_text: false,
                    key_repeat: false,
                },
            },
        )
    }

    fn destination(&self) -> Result<String, String> {
        self.local_instance
            .lock()
            .map_err(|_| "Fixture instance poisoned")?
            .clone()
            .ok_or("Fixture has no local instance".into())
    }

    fn queue_event(&self, event: Event) -> Result<(), String> {
        let mut events = self.events.lock().map_err(|_| "Fixture events poisoned")?;
        let sequence = events.len() as u64 + 1;
        events.push(EventRecord {
            sequence,
            created_at: 0,
            event,
        });
        Ok(())
    }

    fn accepted_event(&self, id: String) -> Result<Event, String> {
        Ok(Event::Message {
            from: remote_account(),
            target: Target::AccountDevice {
                public_key: account(),
                device_id: LOCAL_DEVICE.into(),
            },
            protocol: signaling::PROTOCOL.into(),
            payload: signaling::encode(&Envelope {
                version: 1,
                from_instance: remote_instance(),
                to_instance: Some(self.destination()?),
                device_id: REMOTE_DEVICE.into(),
                body: Signal::Accepted {
                    id,
                    allow_control: false,
                },
            })?,
        })
    }

    fn page(&self, after: u64, limit: u32) -> Vec<EventRecord> {
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|record| record.sequence > after)
            .take(limit.min(64) as usize)
            .cloned()
            .collect()
    }

    fn queue_discovery(&self, nonce: &str, instance: &str) -> Result<(), String> {
        let envelope = Envelope {
            version: 1,
            from_instance: instance.into(),
            to_instance: None,
            device_id: REMOTE_DEVICE.into(),
            body: Signal::Discover {
                nonce: nonce.into(),
            },
        };
        let payload = signaling::encode(&envelope)?;
        let mut events = self.events.lock().map_err(|_| "Fixture events poisoned")?;
        let sequence = events.len() as u64 + 1;
        events.push(EventRecord {
            sequence,
            created_at: 0,
            event: Event::Message {
                from: remote_account(),
                target: Target::AccountDevice {
                    public_key: account(),
                    device_id: LOCAL_DEVICE.into(),
                },
                protocol: signaling::PROTOCOL.into(),
                payload,
            },
        });
        Ok(())
    }
}

struct FixtureHandler(Arc<PeerState>);
impl Handler for FixtureHandler {
    async fn handle(&self, app_id: &str, request: SdkRequest) -> Response {
        if app_id != crate::APP_ID {
            return Response::Error {
                code: "fixture_app".into(),
                message: "Unexpected fixture app".into(),
            };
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
                name: "Local fixture".into(),
                platform: "test".into(),
                added_at: 0,
                last_seen_at: 0,
                current: true,
                revoked: false,
            }]),
            SdkRequest::ListPeople => {
                self.0.people_reads.fetch_add(1, AtomicOrdering::SeqCst);
                Response::People(if self.0.connected.load(AtomicOrdering::SeqCst) {
                    vec![AccountRecord {
                        public_key: remote_account(),
                        display_name: Some("Remote fixture".into()),
                        status: ConnectionStatus::Connected,
                        connected_at: Some(0),
                    }]
                } else {
                    Vec::new()
                })
            }
            SdkRequest::SendMessage {
                target,
                protocol,
                payload,
            } if protocol == signaling::PROTOCOL => match self.0.receive(&target, &payload) {
                Ok(()) => Response::Applied,
                Err(message) => Response::Error {
                    code: "fixture_signal".into(),
                    message,
                },
            },
            SdkRequest::PollEvents {
                after_sequence,
                limit,
            } => Response::Events(self.0.page(after_sequence, limit)),
            SdkRequest::WaitEvents {
                after_sequence,
                limit,
                timeout_ms,
            } => {
                if self.0.terminal_event_error.load(AtomicOrdering::SeqCst) {
                    self.0
                        .terminal_event_errors
                        .fetch_add(1, AtomicOrdering::SeqCst);
                    return Response::Error {
                        code: "fixture_events".into(),
                        message: "Owned fixture terminal event failure".into(),
                    };
                }
                let current = self.0.page(after_sequence, limit);
                if !current.is_empty() {
                    return Response::Events(current);
                }
                tokio::time::sleep(Duration::from_millis(timeout_ms.min(20))).await;
                Response::Events(self.0.page(after_sequence, limit))
            }
            _ => Response::Error {
                code: "fixture_request".into(),
                message: "Unexpected fixture request".into(),
            },
        }
    }
}

struct IpcFixture {
    directory: PathBuf,
    endpoint: Endpoint,
    peer: Arc<PeerState>,
    stop: Option<oneshot::Sender<()>>,
    job: Option<JoinHandle<centeral_sdk::Result<()>>>,
}

impl IpcFixture {
    async fn new() -> Result<Self, String> {
        let directory = std::env::temp_dir().join(format!(
            "centeral-controller-lifecycle-{}",
            signaling::fresh_nonce()
        ));
        let endpoint_path = directory.join("endpoint.json");
        let peer = Arc::new(PeerState::new());
        let server = Server::bind(&endpoint_path, FixtureHandler(peer.clone()))
            .await
            .map_err(|error| error.to_string())?;
        let endpoint: Endpoint = serde_json::from_slice(
            &std::fs::read(&endpoint_path).map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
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
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(job) = self.job.as_mut() {
            let result = job
                .await
                .map_err(|_| "Fixture IPC worker panicked")?
                .map_err(|error| error.to_string());
            self.job.take();
            result?;
        }
        if self.directory.exists() {
            std::fs::remove_dir_all(&self.directory).map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

impl Drop for IpcFixture {
    fn drop(&mut self) {
        // Fallback only; each test asserts the ordinary async close barrier.
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

struct BackendState {
    host_started: AtomicBool,
    host_offer_ready: AtomicBool,
    invalid_host_offer: AtomicBool,
    host_panics: AtomicBool,
    host_stop_seen: AtomicBool,
    host_finished: AtomicBool,
    catalog_started: AtomicBool,
    catalog_finished: AtomicBool,
    media_created: AtomicUsize,
    media_dropped: AtomicUsize,
    stop_calls: AtomicUsize,
    first_stop_fails: AtomicBool,
    host_release: watch::Sender<bool>,
    catalog_release: watch::Sender<bool>,
    teardown: watch::Sender<bool>,
}

impl BackendState {
    fn new(first_stop_fails: bool) -> Arc<Self> {
        Arc::new(Self {
            host_started: AtomicBool::new(false),
            host_offer_ready: AtomicBool::new(false),
            invalid_host_offer: AtomicBool::new(false),
            host_panics: AtomicBool::new(false),
            host_stop_seen: AtomicBool::new(false),
            host_finished: AtomicBool::new(false),
            catalog_started: AtomicBool::new(false),
            catalog_finished: AtomicBool::new(false),
            media_created: AtomicUsize::new(0),
            media_dropped: AtomicUsize::new(0),
            stop_calls: AtomicUsize::new(0),
            first_stop_fails: AtomicBool::new(first_stop_fails),
            host_release: watch::channel(false).0,
            catalog_release: watch::channel(false).0,
            teardown: watch::channel(false).0,
        })
    }

    fn release_all(&self) {
        self.teardown.send_replace(true);
        self.host_release.send_replace(true);
        self.catalog_release.send_replace(true);
    }
}

struct FixtureBackend(Arc<BackendState>);

impl MediaBackend for FixtureBackend {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            can_host: true,
            can_control: true,
            uses_system_picker: true,
            unavailable_reason: None,
        }
    }

    fn sources(
        &self,
        _provider: ProviderContext,
    ) -> BoxFuture<'static, Result<Vec<CaptureSource>, String>> {
        let state = self.0.clone();
        let mut release = state.catalog_release.subscribe();
        Box::pin(async move {
            state.catalog_started.store(true, AtomicOrdering::SeqCst);
            while !*release.borrow_and_update() {
                if release.changed().await.is_err() {
                    return Err("Fixture catalogue gate closed".into());
                }
            }
            state.catalog_finished.store(true, AtomicOrdering::SeqCst);
            Ok(vec![CaptureSource {
                id: "fixture-source".into(),
                label: "Fixture source".into(),
                kind: CaptureKind::Display,
                can_control: true,
            }])
        })
    }

    fn start_host(
        &self,
        context: StartContext,
    ) -> BoxFuture<'static, Result<StartedHost, StartFailure>> {
        let state = self.0.clone();
        let mut release = state.host_release.subscribe();
        let mut teardown = state.teardown.subscribe();
        Box::pin(async move {
            let mut stop = context.stop;
            state.host_started.store(true, AtomicOrdering::SeqCst);
            assert!(
                !state.host_panics.load(AtomicOrdering::SeqCst),
                "Owned fixture startup panic before media creation"
            );
            if state.host_offer_ready.load(AtomicOrdering::SeqCst) {
                let mut format = fixture_format();
                if state.invalid_host_offer.load(AtomicOrdering::SeqCst) {
                    format.width = 0;
                }
                state.media_created.fetch_add(1, AtomicOrdering::SeqCst);
                return Ok(StartedHost {
                    media: Box::new(FixtureMedia {
                        state: state.clone(),
                        events: VecDeque::new(),
                    }),
                    offer: fixture_description(),
                    format,
                    control_permitted: false,
                    control_capabilities: ControlCapabilities {
                        committed_text: false,
                        key_repeat: false,
                    },
                });
            }
            let observed_stop = loop {
                if *stop.borrow_and_update() {
                    break true;
                }
                if *teardown.borrow_and_update() {
                    break false;
                }
                tokio::select! {
                    changed = stop.changed() => if changed.is_err() { break false; },
                    _ = teardown.changed() => {},
                }
            };
            if observed_stop {
                state.host_stop_seen.store(true, AtomicOrdering::SeqCst);
            }
            while !*release.borrow_and_update() {
                if release.changed().await.is_err() {
                    break;
                }
            }
            state.host_finished.store(true, AtomicOrdering::SeqCst);
            Err(StartFailure {
                message: "Fixture capture cancelled".into(),
                cleanup: None,
            })
        })
    }

    fn start_viewer(
        &self,
        _context: StartContext,
        _offer: Description,
        _format: VideoFormat,
        _control_permitted: bool,
    ) -> BoxFuture<'static, Result<StartedViewer, StartFailure>> {
        let state = self.0.clone();
        Box::pin(async move {
            state.media_created.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(StartedViewer {
                media: Box::new(FixtureMedia {
                    state,
                    events: VecDeque::from([MediaEvent::Connected, MediaEvent::ControlReady(true)]),
                }),
                answer: Description {
                    sdp: "v=0\r\nfixture-viewer-backend-only\r\n".into(),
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

struct FixtureMedia {
    state: Arc<BackendState>,
    events: VecDeque<MediaEvent>,
}

impl Drop for FixtureMedia {
    fn drop(&mut self) {
        self.state
            .media_dropped
            .fetch_add(1, AtomicOrdering::SeqCst);
    }
}

impl LiveMedia for FixtureMedia {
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
        Ok(())
    }
    fn resume_control(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn pause_control(&mut self) -> BoxFuture<'_, Result<InputReleaseReport, String>> {
        Box::pin(async { Ok(InputReleaseReport::default()) })
    }

    fn stop(&mut self) -> BoxFuture<'_, ShutdownReport> {
        let state = self.state.clone();
        Box::pin(async move {
            let attempt = state.stop_calls.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            if state.first_stop_fails.load(AtomicOrdering::SeqCst) && attempt == 1 {
                ShutdownReport {
                    joined: false,
                    input_release: Some(InputReleaseReport {
                        unreleased_keys: 1,
                        errors: vec!["Fixture release must be retried".into()],
                        ..InputReleaseReport::default()
                    }),
                    errors: vec!["Fixture media cleanup incomplete".into()],
                    ..ShutdownReport::default()
                }
            } else {
                ShutdownReport {
                    joined: true,
                    input_release: Some(InputReleaseReport {
                        released_keys: usize::from(
                            state.first_stop_fails.load(AtomicOrdering::SeqCst),
                        ),
                        ..InputReleaseReport::default()
                    }),
                    ..ShutdownReport::default()
                }
            }
        })
    }
}

async fn open(state: Arc<BackendState>) -> Result<(IpcFixture, WorkspaceOwner), String> {
    let mut fixture = IpcFixture::new().await?;
    match WorkspaceController::attach(fixture.context(), Arc::new(FixtureBackend(state))).await {
        Ok(owner) => Ok((fixture, owner)),
        Err(error) => {
            fixture.close().await?;
            Err(error)
        }
    }
}

async fn close_all(
    fixture: &mut IpcFixture,
    owner: &mut WorkspaceOwner,
    state: &BackendState,
) -> Result<(), String> {
    state.release_all();
    let closed = match owner.shutdown().await {
        Ok(report) => Ok(report),
        Err(_) => owner.shutdown().await,
    };
    let server = fixture.close().await;
    let report = closed?;
    ensure(report.joined, "Workspace cleanup did not join")?;
    server
}

async fn start_view(controller: &WorkspaceController, state: &BackendState) -> Result<(), String> {
    controller
        .request_view_target(
            Target::AccountDevice {
                public_key: remote_account(),
                device_id: REMOTE_DEVICE.into(),
            },
            false,
        )
        .await?;
    wait_for(
        || state.media_created.load(AtomicOrdering::SeqCst) == 1,
        "The owned fixture viewer did not start",
    )
    .await
}

#[tokio::test]
async fn stop_cancels_pending_capture_and_waits_for_its_cleanup() {
    let state = BackendState::new(false);
    let (mut fixture, mut owner) = open(state.clone()).await.expect("owned IPC fixture");
    let controller = owner.controller();
    let mut stop_job = None;
    let outcome: Result<(), String> = async {
        controller.refresh_hosts().await?;
        wait_for(
            || !controller.snapshot().peers.is_empty(),
            "No fixture desktop advertisement",
        )
        .await?;
        let peer = controller
            .snapshot()
            .peers
            .into_iter()
            .next()
            .ok_or("No fixture peer")?;
        controller.request_share(&peer.id, false).await?;
        wait_for(
            || state.host_started.load(AtomicOrdering::SeqCst),
            "Capture start did not enter",
        )
        .await?;
        let stopping = controller.clone();
        stop_job = Some(tokio::spawn(async move { stopping.stop_session().await }));
        wait_for(
            || state.host_stop_seen.load(AtomicOrdering::SeqCst),
            "Capture did not observe Stop during startup",
        )
        .await?;
        let early = tokio::time::timeout(
            Duration::from_millis(50),
            stop_job.as_mut().ok_or("Missing owned Stop job")?,
        )
        .await;
        if early.is_ok() {
            stop_job.take();
            return Err("Stop completed before the capture cleanup gate released".into());
        }
        state.host_release.send_replace(true);
        let result = stop_job.as_mut().ok_or("Missing owned Stop job")?.await;
        stop_job.take();
        result.map_err(|_| "Stop worker panicked")??;
        ensure(
            state.host_finished.load(AtomicOrdering::SeqCst),
            "Capture cleanup was not finished",
        )?;
        ensure(
            controller.snapshot().phase == "ended",
            "Stopped capture did not reach ended state",
        )
    }
    .await;
    state.release_all();
    if let Some(job) = stop_job.as_mut() {
        let _ = job.await;
    }
    stop_job.take();
    let cleanup = close_all(&mut fixture, &mut owner, &state).await;
    assert!(outcome.is_ok(), "{outcome:?}");
    assert!(cleanup.is_ok(), "{cleanup:?}");
}

#[tokio::test]
async fn failed_stop_keeps_media_and_release_report_until_explicit_retry() {
    let state = BackendState::new(true);
    let (mut fixture, mut owner) = open(state.clone()).await.expect("owned IPC fixture");
    let controller = owner.controller();
    let outcome: Result<(), String> = async {
        start_view(&controller, &state).await?;
        ensure(
            owner.shutdown().await.is_err(),
            "First fixture stop unexpectedly succeeded",
        )?;
        let report = owner
            .last_shutdown_report()
            .ok_or("Failed cleanup report was lost")?;
        ensure(!report.joined, "Failed stop claimed all jobs joined")?;
        ensure(
            report
                .input_release
                .as_ref()
                .is_some_and(|release| release.unreleased_keys == 1),
            "Failed stop discarded the unreleased key count",
        )?;
        ensure(
            state.media_dropped.load(AtomicOrdering::SeqCst) == 0,
            "Failed stop dropped the retained media owner",
        )?;
        ensure(
            state.stop_calls.load(AtomicOrdering::SeqCst) == 1,
            "Failed cleanup automatically retried without an explicit request",
        )?;
        let report = owner.shutdown().await?;
        ensure(report.joined, "Explicit cleanup retry did not join")?;
        ensure(
            state.stop_calls.load(AtomicOrdering::SeqCst) == 2,
            "Cleanup retry count changed",
        )?;
        ensure(
            state.media_dropped.load(AtomicOrdering::SeqCst) == 1,
            "Joined media owner was not released",
        )?;
        ensure(
            report
                .input_release
                .as_ref()
                .is_some_and(|release| release.released_keys == 1),
            "Successful retry did not retain the release result",
        )
    }
    .await;
    let cleanup = close_all(&mut fixture, &mut owner, &state).await;
    assert!(outcome.is_ok(), "{outcome:?}");
    assert!(cleanup.is_ok(), "{cleanup:?}");
}

#[tokio::test]
async fn source_catalogue_does_not_block_stop_but_workspace_joins_it() {
    let state = BackendState::new(false);
    let (mut fixture, mut owner) = open(state.clone()).await.expect("owned IPC fixture");
    let controller = owner.controller();
    let outcome: Result<(), String> = async {
        controller.refresh_sources().await?;
        wait_for(
            || state.catalog_started.load(AtomicOrdering::SeqCst),
            "Catalogue did not start",
        )
        .await?;
        tokio::time::timeout(Duration::from_secs(2), controller.stop_session())
            .await
            .map_err(|_| "A pending source catalogue blocked Stop")??;
        ensure(
            !state.catalog_finished.load(AtomicOrdering::SeqCst),
            "Catalogue gate did not remain pending",
        )?;
        {
            let closing = owner.shutdown();
            tokio::pin!(closing);
            let early = tokio::time::timeout(Duration::from_millis(50), &mut closing).await;
            ensure(
                early.is_err(),
                "Workspace claimed quiescence while catalogue still owned work",
            )?;
            state.catalog_release.send_replace(true);
            let report = closing.await?;
            ensure(
                report.joined,
                "Workspace did not join the completed catalogue",
            )?;
        }
        ensure(
            state.catalog_finished.load(AtomicOrdering::SeqCst),
            "Catalogue completion was lost",
        )
    }
    .await;
    let cleanup = close_all(&mut fixture, &mut owner, &state).await;
    assert!(outcome.is_ok(), "{outcome:?}");
    assert!(cleanup.is_ok(), "{cleanup:?}");
}

#[tokio::test]
async fn membership_removal_stops_viewer_without_a_connection_changed_event() {
    let state = BackendState::new(false);
    let (mut fixture, mut owner) = open(state.clone()).await.expect("owned IPC fixture");
    let controller = owner.controller();
    let outcome: Result<(), String> = async {
        start_view(&controller, &state).await?;
        let reads_before = fixture.peer.people_reads.load(AtomicOrdering::SeqCst);
        // Ordinary account removal has no ConnectionChanged event in this fixture.
        fixture.peer.connected.store(false, AtomicOrdering::SeqCst);
        wait_for(
            || state.stop_calls.load(AtomicOrdering::SeqCst) == 1,
            "Membership removal did not close the independently owned media",
        )
        .await?;
        ensure(
            fixture.peer.people_reads.load(AtomicOrdering::SeqCst) > reads_before,
            "Media closure did not follow a fresh membership read",
        )?;
        ensure(
            state.media_dropped.load(AtomicOrdering::SeqCst) == 1,
            "Removed target kept a media owner",
        )?;
        ensure(
            !controller
                .snapshot()
                .session
                .as_ref()
                .is_some_and(|session| session.control_active),
            "Removed target retained active input status",
        )?;
        ensure(
            controller.snapshot().phase == "failed",
            "Target removal did not surface its failure",
        )
    }
    .await;
    let cleanup = close_all(&mut fixture, &mut owner, &state).await;
    assert!(outcome.is_ok(), "{outcome:?}");
    assert!(cleanup.is_ok(), "{cleanup:?}");
}

#[tokio::test]
async fn attach_does_not_respond_to_preexisting_desktop_discovery() {
    let state = BackendState::new(false);
    let mut fixture = IpcFixture::new().await.expect("owned IPC fixture");
    fixture
        .peer
        .queue_discovery(&"f".repeat(64), &"e".repeat(64))
        .expect("valid historical fixture discovery");
    let attached =
        WorkspaceController::attach(fixture.context(), Arc::new(FixtureBackend(state.clone())))
            .await;
    let mut owner = match attached {
        Ok(owner) => owner,
        Err(error) => {
            let cleanup = fixture.close().await;
            panic!("Workspace attach failed: {error}; fixture cleanup: {cleanup:?}");
        }
    };
    let outcome: Result<(), String> = async {
        fixture
            .peer
            .queue_discovery(&"1".repeat(64), &"2".repeat(64))?;
        // Both replies would enter the same FIFO outbox. Receiving the fresh
        // reply therefore also passes any reply incorrectly queued for the old one.
        wait_for(
            || {
                fixture
                    .peer
                    .fresh_available_seen
                    .load(AtomicOrdering::SeqCst)
            },
            "Fresh desktop discovery did not receive a response",
        )
        .await?;
        ensure(
            fixture.peer.available_replies.load(AtomicOrdering::SeqCst) == 1,
            "Attaching replayed an old desktop discovery response",
        )
    }
    .await;
    let cleanup = close_all(&mut fixture, &mut owner, &state).await;
    assert!(outcome.is_ok(), "{outcome:?}");
    assert!(cleanup.is_ok(), "{cleanup:?}");
}

#[tokio::test]
async fn worker_join_failure_stays_failed_on_repeated_shutdown() {
    let state = BackendState::new(false);
    let (mut fixture, mut owner) = open(state.clone()).await.expect("owned IPC fixture");
    let baseline = owner.shutdown().await;
    let initial_owners_closed =
        baseline.as_ref().is_ok_and(|report| report.joined) && owner.worker.is_none();
    if !initial_owners_closed {
        let cleanup = close_all(&mut fixture, &mut owner, &state).await;
        assert!(
            initial_owners_closed,
            "Initial owner closure failed: {baseline:?}"
        );
        assert!(cleanup.is_ok(), "{cleanup:?}");
        return;
    }

    // All real fixture workers have joined. Keep their successful watch result
    // while replacing only the final join handle with an owned failing task.
    owner.closed_report = None;
    owner.last_report = None;
    owner.worker = Some(tokio::spawn(async {
        panic!("Owned fixture worker failure");
    }));
    let outcome: Result<(), String> = async {
        ensure(
            owner
                .results
                .borrow()
                .report
                .as_ref()
                .is_some_and(|report| report.joined),
            "The fixture did not retain its historical joined result",
        )?;
        let first_error = owner
            .shutdown()
            .await
            .err()
            .ok_or("Actual worker failure was reported as successful cleanup")?;
        ensure(
            owner.worker.is_none(),
            "The failed worker handle was not consumed",
        )?;
        let first_report = owner
            .last_shutdown_report()
            .ok_or("The actual worker failure report was lost")?;
        ensure(
            !first_report.joined,
            "The worker failure retained a joined report",
        )?;
        let second_error = owner
            .shutdown()
            .await
            .err()
            .ok_or("Repeated shutdown resurrected the older successful watch result")?;
        ensure(
            second_error == first_error,
            "Repeated shutdown lost the terminal worker failure",
        )?;
        let second_report = owner
            .last_shutdown_report()
            .ok_or("Repeated shutdown discarded the failure report")?;
        ensure(
            !second_report.joined,
            "Repeated shutdown changed failed ownership to joined",
        )?;
        ensure(
            second_report.errors == first_report.errors,
            "Repeated shutdown replaced the actual worker failure evidence",
        )?;
        ensure(
            owner.closed_report.is_none(),
            "Failed ownership was cached as successful closure",
        )
    }
    .await;

    // If an assertion failed before shutdown consumed the injected handle, join
    // it here once. The original controller/native owner was closed above.
    if let Some(job) = owner.worker.as_mut() {
        let _ = job.await;
    }
    owner.worker.take();
    let cleanup = fixture.close().await;
    assert!(outcome.is_ok(), "{outcome:?}");
    assert!(cleanup.is_ok(), "{cleanup:?}");
}

// Only the request's age changes; the actual actor handles Accepted and tick.
// This keeps the regression deterministic without waiting a minute or replacing
// the SDK/controller event, signaling, cancellation or cleanup paths.
async fn expire_request_clock(
    controller: &WorkspaceController,
    event_before_tick: Option<Event>,
) -> Result<(), String> {
    let (reply, result) = oneshot::channel();
    controller
        .commands
        .send(Command::AgeRequestForTest(
            NEGOTIATION_TTL + Duration::from_secs(1),
            event_before_tick,
            reply,
        ))
        .await
        .map_err(|_| "Fixture actor closed before age command")?;
    let present = tokio::time::timeout(Duration::from_secs(8), result)
        .await
        .map_err(|_| "Fixture age command timed out")?
        .map_err(|_| "Fixture age command lost its reply")?;
    ensure(
        present,
        "Fixture request disappeared before its deadline check",
    )
}

#[derive(Clone, Copy)]
enum WaitingEnd {
    Offer,
    LocalStop,
    RemoteStop,
    ConnectionRemoved,
}

async fn accepted_source_wait(incoming_share: bool, end: WaitingEnd) -> Result<(), String> {
    let state = BackendState::new(false);
    let (mut fixture, mut owner) = open(state.clone()).await?;
    fixture.peer.hold_offer.store(true, AtomicOrdering::SeqCst);
    let controller = owner.controller();
    let outcome: Result<(), String> = async {
        let id = if incoming_share {
            controller.refresh_hosts().await?;
            wait_for(
                || !controller.snapshot().peers.is_empty(),
                "No fixture discovery reply",
            )
            .await?;
            let id = signaling::fresh_nonce();
            fixture.peer.queue(
                fixture.peer.destination()?,
                Signal::Probe {
                    id: id.clone(),
                    generation: 7,
                    want_control: false,
                    sharing: true,
                    route: SelectedRoute::Direct,
                },
            )?;
            wait_for(
                || {
                    controller
                        .snapshot()
                        .incoming
                        .iter()
                        .any(|item| item.id == id)
                },
                "Incoming Share did not complete challenge confirmation",
            )
            .await?;
            controller.accept(&id, false).await?;
            id
        } else {
            controller
                .request_view_target(
                    Target::AccountDevice {
                        public_key: remote_account(),
                        device_id: REMOTE_DEVICE.into(),
                    },
                    false,
                )
                .await?;
            wait_for(
                || {
                    controller.snapshot().phase == "negotiating"
                        && fixture
                            .peer
                            .held_offer
                            .lock()
                            .is_ok_and(|offer| offer.is_some())
                },
                "Accepted View did not reach deferred Offer",
            )
            .await?;
            controller
                .snapshot()
                .session
                .ok_or("Missing accepted session")?
                .id
        };
        expire_request_clock(&controller, None).await?;
        ensure(
            controller.snapshot().error.is_none(),
            "Accepted source selection incorrectly expired",
        )?;
        ensure(
            state.media_created.load(AtomicOrdering::SeqCst) == 0,
            "Media started before the host selected a source",
        )?;
        match end {
            WaitingEnd::Offer => {
                fixture.peer.offer(fixture.peer.destination()?, id, false)?;
                wait_for(
                    || state.media_created.load(AtomicOrdering::SeqCst) == 1,
                    "Offer after delayed consent was not accepted",
                )
                .await?;
                controller.stop_session().await?;
                ensure(
                    state.media_dropped.load(AtomicOrdering::SeqCst) == 1,
                    "Delayed-offer media was not ordinarily stopped",
                )?;
            }
            WaitingEnd::LocalStop => {
                controller.stop_session().await?;
                ensure(
                    fixture.peer.stops_received.load(AtomicOrdering::SeqCst) == 1,
                    "Local Stop was not dispatched exactly once",
                )?;
            }
            WaitingEnd::RemoteStop => {
                fixture
                    .peer
                    .queue(fixture.peer.destination()?, Signal::Stop { id })?;
                wait_for(
                    || controller.snapshot().phase == "ended",
                    "Remote Stop did not end source wait",
                )
                .await?;
                ensure(
                    fixture.peer.stops_received.load(AtomicOrdering::SeqCst) == 0,
                    "Remote Stop was echoed back",
                )?;
            }
            WaitingEnd::ConnectionRemoved => {
                fixture.peer.connected.store(false, AtomicOrdering::SeqCst);
                fixture
                    .peer
                    .queue_event(Event::ConnectionChanged(AccountRecord {
                        public_key: remote_account(),
                        display_name: None,
                        status: ConnectionStatus::Blocked,
                        connected_at: None,
                    }))?;
                wait_for(
                    || {
                        controller.snapshot().error.as_deref()
                            == Some("The desktop connection or linked device was removed")
                    },
                    "Account removal did not end accepted wait",
                )
                .await?;
            }
        }
        Ok(())
    }
    .await;
    let cleanup = close_all(&mut fixture, &mut owner, &state).await;
    outcome.and(cleanup)
}

#[tokio::test]
async fn accepted_direct_view_survives_source_selection_then_accepts_offer() {
    accepted_source_wait(false, WaitingEnd::Offer)
        .await
        .expect("owned delayed View fixture");
}
#[tokio::test]
async fn accepted_incoming_share_survives_source_selection_then_accepts_offer() {
    accepted_source_wait(true, WaitingEnd::Offer)
        .await
        .expect("owned delayed Share fixture");
}
#[tokio::test]
async fn accepted_direct_source_wait_can_be_stopped_locally() {
    accepted_source_wait(false, WaitingEnd::LocalStop)
        .await
        .expect("owned Stop fixture");
}
#[tokio::test]
async fn accepted_direct_source_wait_remote_stop_does_not_bounce() {
    accepted_source_wait(false, WaitingEnd::RemoteStop)
        .await
        .expect("owned remote Stop fixture");
}
#[tokio::test]
async fn accepted_direct_source_wait_ends_on_account_removal_event() {
    accepted_source_wait(false, WaitingEnd::ConnectionRemoved)
        .await
        .expect("owned account-removal fixture");
}

async fn preconsent_deadline(late_acceptance: bool) -> Result<(), String> {
    let state = BackendState::new(false);
    let (mut fixture, mut owner) = open(state.clone()).await?;
    fixture
        .peer
        .hold_acceptance
        .store(true, AtomicOrdering::SeqCst);
    let controller = owner.controller();
    let outcome: Result<(), String> = async {
        controller
            .request_view_target(
                Target::AccountDevice {
                    public_key: remote_account(),
                    device_id: REMOTE_DEVICE.into(),
                },
                false,
            )
            .await?;
        wait_for(
            || {
                fixture
                    .peer
                    .acceptance_withheld
                    .load(AtomicOrdering::SeqCst)
            },
            "Fixture did not withhold the actual acceptance",
        )
        .await?;
        let id = controller
            .snapshot()
            .session
            .ok_or("Missing pre-consent session")?
            .id;
        let event = if late_acceptance {
            Some(fixture.peer.accepted_event(id.clone())?)
        } else {
            None
        };
        expire_request_clock(&controller, event).await?;
        ensure(
            controller.snapshot().error.as_deref() == Some("The desktop request expired"),
            "Pre-consent deadline was extended by absent or late acceptance",
        )?;
        fixture.peer.offer(fixture.peer.destination()?, id, false)?;
        fixture
            .peer
            .queue_discovery(&"1".repeat(64), &remote_instance())?;
        wait_for(
            || {
                fixture
                    .peer
                    .fresh_available_seen
                    .load(AtomicOrdering::SeqCst)
            },
            "Actor did not process the post-expiry event barrier",
        )
        .await?;
        ensure(
            state.media_created.load(AtomicOrdering::SeqCst) == 0,
            "A late Offer revived the expired request",
        )
    }
    .await;
    let cleanup = close_all(&mut fixture, &mut owner, &state).await;
    outcome.and(cleanup)
}

#[tokio::test]
async fn direct_request_without_acceptance_still_expires() {
    preconsent_deadline(false)
        .await
        .expect("owned pre-consent fixture");
}
#[tokio::test]
async fn late_accepted_before_tick_cannot_revive_preconsent_request() {
    preconsent_deadline(true)
        .await
        .expect("owned late Accepted fixture");
}

#[derive(Clone, Copy)]
enum HostFailure {
    Capture,
    InvalidOffer,
    RejectedOffer,
    RejectedStop,
    RetainedCleanup,
    RemoteStop,
}

async fn host_source_failure(kind: HostFailure) -> Result<(), String> {
    let state = BackendState::new(matches!(kind, HostFailure::RetainedCleanup));
    state.host_offer_ready.store(
        matches!(
            kind,
            HostFailure::InvalidOffer | HostFailure::RejectedOffer | HostFailure::RetainedCleanup
        ),
        AtomicOrdering::SeqCst,
    );
    state.invalid_host_offer.store(
        matches!(
            kind,
            HostFailure::InvalidOffer | HostFailure::RetainedCleanup
        ),
        AtomicOrdering::SeqCst,
    );
    let (mut fixture, mut owner) = open(state.clone()).await?;
    fixture.peer.reject_offer.store(
        matches!(kind, HostFailure::RejectedOffer),
        AtomicOrdering::SeqCst,
    );
    fixture.peer.reject_stop.store(
        matches!(kind, HostFailure::RejectedStop),
        AtomicOrdering::SeqCst,
    );
    let controller = owner.controller();
    let outcome: Result<(), String> = async {
        controller.refresh_hosts().await?;
        wait_for(
            || !controller.snapshot().peers.is_empty(),
            "No host fixture peer",
        )
        .await?;
        let peer = controller
            .snapshot()
            .peers
            .into_iter()
            .next()
            .ok_or("Missing host fixture peer")?;
        controller.request_share(&peer.id, false).await?;
        wait_for(
            || state.host_started.load(AtomicOrdering::SeqCst),
            "Host did not enter source selection",
        )
        .await?;
        if matches!(kind, HostFailure::RemoteStop) {
            state.host_release.send_replace(true);
            let id = controller
                .snapshot()
                .session
                .ok_or("Missing host session")?
                .id;
            fixture
                .peer
                .queue(fixture.peer.destination()?, Signal::Stop { id })?;
            wait_for(
                || controller.snapshot().phase == "ended",
                "Remote Stop did not join pending picker",
            )
            .await?;
            ensure(
                state.host_stop_seen.load(AtomicOrdering::SeqCst)
                    && state.host_finished.load(AtomicOrdering::SeqCst),
                "Pending capture did not observe and finish remote Stop",
            )?;
            ensure(
                fixture.peer.stops_received.load(AtomicOrdering::SeqCst) == 0,
                "Cancelled start completion caused an extra Stop",
            )?;
        } else {
            if matches!(kind, HostFailure::Capture | HostFailure::RejectedStop) {
                state.release_all();
            }
            wait_for(
                || fixture.peer.stops_received.load(AtomicOrdering::SeqCst) >= 1,
                "Failed host source selection did not notify the waiting viewer",
            )
            .await?;
            fixture
                .peer
                .queue_discovery(&"1".repeat(64), &remote_instance())?;
            wait_for(
                || {
                    fixture
                        .peer
                        .fresh_available_seen
                        .load(AtomicOrdering::SeqCst)
                },
                "Actor did not process the post-failure event barrier",
            )
            .await?;
            ensure(
                fixture.peer.stops_received.load(AtomicOrdering::SeqCst) == 1,
                "Failed terminal signaling retried automatically",
            )?;
            ensure(
                controller.snapshot().error.is_some(),
                "Local failure was discarded",
            )?;
            if matches!(kind, HostFailure::RetainedCleanup) {
                let snapshot = controller.snapshot();
                let id = snapshot
                    .session
                    .ok_or("Incomplete cleanup lost its session")?
                    .id;
                ensure(
                    state.stop_calls.load(AtomicOrdering::SeqCst) == 1
                        && state.media_dropped.load(AtomicOrdering::SeqCst) == 0
                        && snapshot
                            .release_report
                            .is_some_and(|report| report.unreleased_keys == 1),
                    "First cleanup did not retain its media and input-release failure",
                )?;
                // The SDK completion can precede the observer failure. Deliver that
                // late observation through the real Actor handler deterministically.
                let (reply, observed) = oneshot::channel();
                controller
                    .commands
                    .send(Command::ObserveSendFailureForTest(
                        OutboxFailure {
                            critical: true,
                            error: "Controlled late terminal failure".into(),
                            operation_id: Some(id),
                        },
                        reply,
                    ))
                    .await
                    .map_err(|_| "Actor closed before late failure".to_owned())?;
                tokio::time::timeout(Duration::from_secs(8), observed)
                    .await
                    .map_err(|_| "Late failure observation timed out".to_owned())?
                    .map_err(|_| "Late failure observation was lost".to_owned())?;
                let snapshot = controller.snapshot();
                ensure(
                    state.stop_calls.load(AtomicOrdering::SeqCst) == 1
                        && state.media_dropped.load(AtomicOrdering::SeqCst) == 0
                        && snapshot.session.is_some()
                        && snapshot
                            .release_report
                            .is_some_and(|report| report.unreleased_keys == 1)
                        && snapshot.error.as_deref() == Some("Controlled late terminal failure"),
                    "Terminal failure retried or discarded incomplete cleanup",
                )?;
                ensure(
                    fixture.peer.stops_received.load(AtomicOrdering::SeqCst) == 1,
                    "Late terminal failure resent Stop",
                )?;
                controller.stop_session().await?;
                let snapshot = controller.snapshot();
                ensure(
                    state.stop_calls.load(AtomicOrdering::SeqCst) == 2
                        && state.media_dropped.load(AtomicOrdering::SeqCst) == 1
                        && snapshot.phase == "ended"
                        && snapshot.release_report.is_some_and(|report| {
                            report.unreleased_keys == 0 && report.released_keys == 1
                        }),
                    "Explicit Stop did not retry retained media cleanup",
                )?;
            }
            ensure(
                state.media_created.load(AtomicOrdering::SeqCst)
                    == state.media_dropped.load(AtomicOrdering::SeqCst),
                "Failed Offer retained otherwise-joined fixture media",
            )?;
        }
        Ok(())
    }
    .await;
    let cleanup = if matches!(kind, HostFailure::RejectedStop) {
        state.release_all();
        let closed = owner.shutdown().await;
        let server = fixture.close().await;
        closed
            .and_then(|report| {
                ensure(report.joined, "Rejected-Stop fixture workers did not join")?;
                ensure(
                    report
                        .errors
                        .iter()
                        .any(|error| error.contains("Controlled Stop rejection")),
                    "Failed Stop delivery was lost from the bounded final report",
                )
            })
            .and(server)
    } else {
        close_all(&mut fixture, &mut owner, &state).await
    };
    outcome.and(cleanup)
}

#[tokio::test]
async fn direct_host_capture_failure_notifies_waiting_viewer() {
    host_source_failure(HostFailure::Capture)
        .await
        .expect("owned capture failure fixture");
}
#[tokio::test]
async fn direct_host_invalid_offer_notifies_waiting_viewer() {
    host_source_failure(HostFailure::InvalidOffer)
        .await
        .expect("owned invalid Offer fixture");
}
#[tokio::test]
async fn direct_host_rejected_offer_notifies_waiting_viewer() {
    host_source_failure(HostFailure::RejectedOffer)
        .await
        .expect("owned rejected Offer fixture");
}
#[tokio::test]
async fn failed_direct_host_terminal_notification_is_retained_without_retry() {
    host_source_failure(HostFailure::RejectedStop)
        .await
        .expect("owned rejected Stop fixture");
}
#[tokio::test]
async fn late_terminal_failure_does_not_retry_retained_cleanup() {
    host_source_failure(HostFailure::RetainedCleanup)
        .await
        .expect("owned retained cleanup fixture");
}

#[tokio::test]
async fn remote_stop_during_source_selection_does_not_notify_again() {
    host_source_failure(HostFailure::RemoteStop)
        .await
        .expect("owned capture cancellation fixture");
}

#[tokio::test]
async fn direct_host_start_panic_notifies_but_retains_cleanup_uncertainty() {
    let state = BackendState::new(false);
    state.host_panics.store(true, AtomicOrdering::SeqCst);
    let (mut fixture, mut owner) = open(state.clone()).await.expect("owned panic fixture");
    let controller = owner.controller();
    let outcome: Result<(), String> = async {
        controller.refresh_hosts().await?;
        wait_for(
            || !controller.snapshot().peers.is_empty(),
            "No panic fixture peer",
        )
        .await?;
        let peer = controller
            .snapshot()
            .peers
            .into_iter()
            .next()
            .ok_or("Missing panic fixture peer")?;
        controller.request_share(&peer.id, false).await?;
        wait_for(
            || fixture.peer.stops_received.load(AtomicOrdering::SeqCst) == 1,
            "Panic did not notify the waiting viewer",
        )
        .await?;
        wait_for(
            || {
                controller
                    .snapshot()
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("start worker panicked"))
            },
            "Panic error was not retained",
        )
        .await?;
        ensure(
            state.media_created.load(AtomicOrdering::SeqCst) == 0,
            "Panic fixture unexpectedly created a native/media owner",
        )?;
        ensure(
            controller.snapshot().session.is_some(),
            "Unknown owner was falsely retired",
        )
    }
    .await;
    state.release_all();
    // This fixture panics before creating any native/media owner. Normal
    // shutdown joins its actual IPC/outbox jobs, but correctly reports unknown
    // production ownership. Only then cancel/join this retained idle test actor;
    // do not clear cleanup_uncertain or claim ordinary workspace closure.
    let shutdown = owner.shutdown().await;
    let retained = owner.last_shutdown_report();
    let cancelled = if let Some(worker) = owner.worker.take() {
        worker.abort();
        worker.await.is_err_and(|error| error.is_cancelled())
    } else {
        false
    };
    let server = fixture.close().await;
    assert!(outcome.is_ok(), "{outcome:?}");
    assert!(shutdown.is_err() && retained.is_some_and(|report| !report.joined));
    assert!(cancelled && server.is_ok(), "{server:?}");
}

#[tokio::test]
async fn terminal_event_error_survives_worker_closure_and_idle_shutdown() {
    async fn observe_workers(
        controller: &WorkspaceController,
        close_event_receiver: bool,
        close_outbox_queues: bool,
    ) -> Result<(bool, bool), String> {
        let (reply, observed) = oneshot::channel();
        controller
            .commands
            .send(Command::ObserveWorkersForTest {
                close_event_receiver,
                close_outbox_queues,
                reply,
            })
            .await
            .map_err(|_| "Fixture actor command channel closed".to_owned())?;
        observed
            .await
            .map_err(|_| "Fixture worker observation was lost".to_owned())
    }

    for (terminal_error, outbox_first) in
        [(true, false), (false, false), (true, true), (false, true)]
    {
        let state = BackendState::new(false);
        let (mut fixture, mut owner) = open(state.clone()).await.expect("owned IPC fixture");
        let controller = owner.controller();
        let outcome = tokio::time::timeout(Duration::from_secs(8), async {
            ensure(
                controller.snapshot().session.is_none(),
                "Fixture unexpectedly started media",
            )?;
            if outbox_first {
                observe_workers(&controller, false, true).await?;
                loop {
                    let (event_closed, outbox_closed) =
                        observe_workers(&controller, false, false).await?;
                    ensure(
                        !event_closed,
                        "Event worker closed before the outbox-first injection",
                    )?;
                    if outbox_closed {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                ensure(
                    controller.snapshot().error.as_deref()
                        == Some("Desktop signaling worker closed"),
                    "Standalone unexpected outbox closure did not report its failure",
                )?;
            }
            fixture
                .peer
                .terminal_event_error
                .store(terminal_error, AtomicOrdering::SeqCst);
            if !terminal_error {
                observe_workers(&controller, true, false).await?;
            }
            loop {
                if observe_workers(&controller, false, false).await? == (true, true) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let snapshot = controller.snapshot();
            ensure(
                snapshot.phase == "failed" && snapshot.session.is_none(),
                "Idle failure state changed",
            )?;
            let error = snapshot
                .error
                .ok_or("Terminal worker closure was silently ignored")?;
            if terminal_error {
                ensure(
                    fixture
                        .peer
                        .terminal_event_errors
                        .load(AtomicOrdering::SeqCst)
                        == 1,
                    "Fixture did not deliver exactly one terminal SDK error",
                )?;
                ensure(
                    error.contains("Owned fixture terminal event failure"),
                    "Closed channels replaced the original Provider event error",
                )?;
                ensure(
                    !error.contains("worker closed"),
                    "Generic signaling closure replaced the cause",
                )?;
            } else {
                ensure(
                    error == "The Provider event stream closed",
                    "Unexpected Provider EOF was replaced by the lower-priority outbox closure",
                )?;
            }
            Ok::<(), String>(())
        })
        .await
        .map_err(|_| "Event and signaling workers did not both settle".to_owned())
        .and_then(|result| result);
        // Join the real idle actor, event/outbox jobs and owned IPC server even
        // when the diagnostic assertion fails; no native media was constructed.
        let cleanup = close_all(&mut fixture, &mut owner, &state).await;
        let actor_joined = owner.worker.is_none();
        let server_joined = fixture.job.is_none();
        assert!(
            outcome.is_ok(),
            "terminal_error={terminal_error}, outbox_first={outbox_first}: {outcome:?}"
        );
        assert!(cleanup.is_ok(), "{cleanup:?}");
        assert!(
            actor_joined && server_joined,
            "An owned fixture job was retained"
        );
    }
}
