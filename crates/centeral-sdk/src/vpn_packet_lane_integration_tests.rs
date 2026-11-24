//! Own loopback IPC tests; mock Provider authorization, no external peer or routes.
use super::*;
use crate::protocol::{ConnectionPolicy, EventRecord, SessionPeerRecord, SessionRecord};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Clone)]
struct Fake {
    state: Arc<FakeState>,
}
struct FakeState {
    binding: VpnPacketBinding,
    calls: AtomicUsize,
    wrong_peer: AtomicBool,
    closed: AtomicBool,
    fail_after: AtomicUsize,
    sent: Mutex<Vec<Vec<u8>>>,
    events: Mutex<Vec<EventRecord>>,
}
impl Fake {
    fn new() -> Self {
        Self {
            state: Arc::new(FakeState {
                binding: super::tests::binding(),
                calls: AtomicUsize::new(0),
                wrong_peer: AtomicBool::new(false),
                closed: AtomicBool::new(false),
                fail_after: AtomicUsize::new(usize::MAX),
                sent: Mutex::new(Vec::new()),
                events: Mutex::new(Vec::new()),
            }),
        }
    }
}
impl Handler for Fake {
    async fn vpn_packet_lane_admission(&self, _app: &str, _session: &str) -> Result<()> {
        Ok(())
    }
    async fn vpn_packet_lane_send(&self, app: &str, session: &str, payload: Vec<u8>) -> Response {
        self.handle(
            app,
            Request::SessionSendDatagram {
                session_id: session.into(),
                payload,
            },
        )
        .await
    }
    async fn handle(&self, app: &str, request: Request) -> Response {
        self.state.calls.fetch_add(1, Ordering::SeqCst);
        let b = &self.state.binding;
        let reject = || Response::Error {
            code: "fixture_rejected".into(),
            message: "Owned fixture rejection".into(),
        };
        if app != "com.smallthingz.centeral.network" {
            return reject();
        }
        match request {
            Request::GetIdentity => Response::Identity {
                public_key: b.account_public_key.clone(),
                connection_policy: ConnectionPolicy::Open,
            },
            Request::GetSessionOperation { operation } => {
                Response::SessionOperation((operation == b.operation).then(|| SessionRecord {
                    id: b.session_id.clone(),
                    owner_app: app.into(),
                    target: Target::AccountDevice {
                        public_key: b.peer_account.clone(),
                        device_id: b.peer_device.clone(),
                    },
                    protocol: PROTOCOL.into(),
                    transport: SessionTransport::Datagram,
                    status: if self.state.closed.load(Ordering::SeqCst) {
                        SessionStatus::Closed
                    } else {
                        SessionStatus::Open
                    },
                    metadata: Default::default(),
                    created_at: 0,
                }))
            }
            Request::GetSessionPeer { session_id } if session_id == b.session_id => {
                Response::SessionPeer(SessionPeerRecord {
                    session_id,
                    account_public_key: b.peer_account.clone(),
                    device_id: if self.state.wrong_peer.load(Ordering::SeqCst) {
                        "replacement".into()
                    } else {
                        b.peer_device.clone()
                    },
                    initiated_by_local: true,
                })
            }
            Request::SessionSendDatagram {
                session_id,
                payload,
            } if session_id == b.session_id => {
                let mut sent = self.state.sent.lock().unwrap();
                if sent.len() >= self.state.fail_after.load(Ordering::SeqCst) {
                    return reject();
                }
                sent.push(payload);
                Response::Applied
            }
            Request::WaitEvents {
                after_sequence,
                limit,
                ..
            } => Response::Events(
                self.state
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|r| r.sequence > after_sequence)
                    .take(limit as usize)
                    .cloned()
                    .collect(),
            ),
            _ => reject(),
        }
    }
}
struct Fixture {
    _directory: tempfile::TempDir,
    endpoint: Endpoint,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<Result<()>>>,
}
impl Fixture {
    async fn start(fake: Fake) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("endpoint.json");
        let server = crate::Server::bind(&path, fake).await.unwrap();
        let endpoint = serde_json::from_slice(&tokio::fs::read(path).await.unwrap()).unwrap();
        let (stop, receive) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_until(async {
            let _ = receive.await;
        }));
        Self {
            _directory: directory,
            endpoint,
            stop: Some(stop),
            task: Some(task),
        }
    }
    async fn finish(mut self) {
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(Duration::from_secs(5), self.task.take().unwrap())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}
fn packet(from_client: bool) -> Vec<u8> {
    let mut ip = vec![0; 24];
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&24u16.to_be_bytes());
    ip[8] = 64;
    ip[9] = 17;
    let (src, dst) = if from_client {
        ([10, 4, 0, 2], [8, 8, 8, 8])
    } else {
        ([8, 8, 8, 8], [10, 4, 0, 2])
    };
    ip[12..16].copy_from_slice(&src);
    ip[16..20].copy_from_slice(&dst);
    ip[20..].copy_from_slice(&[0, 255, 128, 7]);
    let mut frame = b"CVPN\x01\x00".to_vec();
    frame.extend_from_slice(&24u16.to_be_bytes());
    frame.extend(ip);
    frame
}

#[tokio::test]
async fn endpoint_authentication_precedes_all_provider_calls() {
    let fake = Fake::new();
    let fixture = Fixture::start(fake.clone()).await;
    let mut wrong = fixture.endpoint.clone();
    wrong.token = "ff".repeat(32);
    assert!(
        VpnPacketLane::connect(
            wrong,
            "com.smallthingz.centeral.network".into(),
            fake.state.binding.clone()
        )
        .await
        .is_err()
    );
    assert_eq!(fake.state.calls.load(Ordering::SeqCst), 0);
    fixture.finish().await;
}
#[tokio::test]
async fn exact_operation_and_authenticated_peer_are_required() {
    let fake = Fake::new();
    let fixture = Fixture::start(fake.clone()).await;
    let mut wrong = fake.state.binding.clone();
    wrong.operation.sequence += 1;
    assert!(
        VpnPacketLane::connect(
            fixture.endpoint.clone(),
            "com.smallthingz.centeral.network".into(),
            wrong
        )
        .await
        .is_err()
    );
    fake.state.wrong_peer.store(true, Ordering::SeqCst);
    assert!(
        VpnPacketLane::connect(
            fixture.endpoint.clone(),
            "com.smallthingz.centeral.network".into(),
            fake.state.binding.clone()
        )
        .await
        .is_err()
    );
    assert!(fake.state.sent.lock().unwrap().is_empty());
    fixture.finish().await;
}
#[tokio::test]
async fn actual_binary_exchange_preserves_payload_and_clean_close_releases_reader() {
    let fake = Fake::new();
    let incoming = packet(false);
    fake.state.events.lock().unwrap().push(EventRecord {
        sequence: 11,
        created_at: 0,
        event: Event::SessionDatagram {
            session_id: fake.state.binding.session_id.clone(),
            payload: incoming.clone(),
        },
    });
    let fixture = Fixture::start(fake.clone()).await;
    let mut lane = VpnPacketLane::connect(
        fixture.endpoint.clone(),
        "com.smallthingz.centeral.network".into(),
        fake.state.binding.clone(),
    )
    .await
    .unwrap();
    assert!(
        VpnPacketLane::connect(
            fixture.endpoint.clone(),
            "com.smallthingz.centeral.network".into(),
            fake.state.binding.clone()
        )
        .await
        .is_err()
    );
    let outgoing = packet(true);
    assert_eq!(
        lane.exchange(vec![outgoing.clone()], 0).await.unwrap(),
        vec![incoming]
    );
    assert_eq!(*fake.state.sent.lock().unwrap(), vec![outgoing]);
    lane.close().await.unwrap();
    drop(lane);
    let mut successor = VpnPacketLane::connect(
        fixture.endpoint.clone(),
        "com.smallthingz.centeral.network".into(),
        fake.state.binding.clone(),
    )
    .await
    .unwrap();
    successor.close().await.unwrap();
    fixture.finish().await;
}
#[tokio::test]
async fn partial_send_failure_poisoning_prevents_replay() {
    let fake = Fake::new();
    fake.state.fail_after.store(1, Ordering::SeqCst);
    let fixture = Fixture::start(fake.clone()).await;
    let mut lane = VpnPacketLane::connect(
        fixture.endpoint.clone(),
        "com.smallthingz.centeral.network".into(),
        fake.state.binding.clone(),
    )
    .await
    .unwrap();
    let packet = packet(true);
    assert!(
        lane.exchange(vec![packet.clone(), packet.clone()], 0)
            .await
            .is_err()
    );
    assert_eq!(fake.state.sent.lock().unwrap().len(), 1);
    assert!(lane.exchange(vec![packet], 0).await.is_err());
    assert_eq!(fake.state.sent.lock().unwrap().len(), 1);
    assert!(lane.close().await.is_err());
    drop(lane);
    fixture.finish().await;
}
#[tokio::test]
async fn idle_peer_revocation_closes_lane_without_waiting_for_an_ip_packet() {
    let fake = Fake::new();
    let fixture = Fixture::start(fake.clone()).await;
    let mut lane = VpnPacketLane::connect(
        fixture.endpoint.clone(),
        "com.smallthingz.centeral.network".into(),
        fake.state.binding.clone(),
    )
    .await
    .unwrap();
    fake.state.wrong_peer.store(true, Ordering::SeqCst);
    assert!(lane.exchange(Vec::new(), 0).await.is_err());
    assert!(fake.state.sent.lock().unwrap().is_empty());
    drop(lane);
    fixture.finish().await;
}
