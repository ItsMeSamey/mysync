//! In-process fake Provider tests only. No SDK framing, peer network, native
//! capture, input injection, or remote process completion is established here.

use super::*;
use crate::sdk_datagram::{APP_ID, ProviderFuture, ROUTE_PROTOCOL, SessionInitiator};
use crate::types::StreamBinding;
use centeral_sdk::protocol::{SessionRecord, SessionTransport};
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex as StdMutex;

type TestResult = Result<(), String>;
type CaseFuture<'a> = Pin<Box<dyn Future<Output = TestResult> + 'a>>;
const TEST_WAIT: Duration = Duration::from_secs(2);

fn require(condition: bool, message: &str) -> TestResult {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

fn include_cleanup(result: TestResult, cleanup: TestResult) -> TestResult {
    match (result, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(error), Err(cleanup)) => Err(format!("{error}; cleanup also failed: {cleanup}")),
    }
}

fn binding() -> RouteBinding {
    RouteBinding {
        provider: ProviderContext {
            account_id: "fixture-a".into(),
            generation: 3,
            endpoint: centeral_sdk::Endpoint {
                port: 1,
                token: "a".repeat(64),
            },
        },
        stream: StreamBinding {
            local_account: "fixture-a".into(),
            remote_account: "fixture-b".into(),
            session_id: "fixture-stream".into(),
            generation: 7,
        },
        local_device: "device-a".into(),
        remote_device: "device-b".into(),
        local_instance: "b".repeat(64),
        remote_instance: "c".repeat(64),
        provider_session_id: "fixture-provider-session".into(),
        initiator: SessionInitiator::Local,
        route_nonce: "d".repeat(64),
    }
}

fn reverse_binding(original: &RouteBinding) -> RouteBinding {
    let mut value = original.clone();
    value.provider.account_id = original.stream.remote_account.clone();
    value.provider.generation += 1;
    value.provider.endpoint.token = "e".repeat(64);
    value.stream.local_account = original.stream.remote_account.clone();
    value.stream.remote_account = original.stream.local_account.clone();
    value.local_device = original.remote_device.clone();
    value.remote_device = original.local_device.clone();
    value.local_instance = original.remote_instance.clone();
    value.remote_instance = original.local_instance.clone();
    value.initiator = SessionInitiator::Remote;
    value
}

fn session(binding: &RouteBinding, status: SessionStatus) -> SessionRecord {
    SessionRecord {
        id: binding.provider_session_id.clone(),
        owner_app: APP_ID.into(),
        target: binding.expected_target(),
        protocol: ROUTE_PROTOCOL.into(),
        transport: SessionTransport::Datagram,
        status,
        metadata: binding.metadata(),
        created_at: 0,
    }
}

// A controlled fake, not a running Provider. Watch gates retain state so tests
// cannot lose a wakeup between seeing a request and releasing its response.
struct FakeProvider {
    binding: RouteBinding,
    sent: StdMutex<Vec<Vec<u8>>>,
    entered: watch::Sender<usize>,
    finished: watch::Sender<usize>,
    send_gate: watch::Sender<bool>,
    closes: AtomicU64,
    close_error: bool,
}

impl FakeProvider {
    fn new(binding: RouteBinding, close_error: bool) -> Self {
        Self {
            binding,
            sent: StdMutex::new(Vec::new()),
            entered: watch::channel(0).0,
            finished: watch::channel(0).0,
            send_gate: watch::channel(true).0,
            closes: AtomicU64::new(0),
            close_error,
        }
    }

    async fn wait_count(sender: &watch::Sender<usize>, count: usize) -> TestResult {
        let mut receiver = sender.subscribe();
        tokio::time::timeout(TEST_WAIT, async {
            loop {
                if *receiver.borrow() >= count {
                    return Ok(());
                }
                receiver
                    .changed()
                    .await
                    .map_err(|_| "Fake request observer closed".to_owned())?;
            }
        })
        .await
        .map_err(|_| "Fake Provider request did not reach its gate".to_owned())?
    }

    fn release(&self) {
        self.send_gate.send_replace(true);
    }
}

impl DatagramProvider for FakeProvider {
    fn binding(&self) -> &RouteBinding {
        &self.binding
    }

    fn send_datagram(&self, payload: Vec<u8>) -> ProviderFuture<'_, TestResult> {
        Box::pin(async move {
            self.sent
                .lock()
                .map_err(|_| "Fake packet log poisoned")?
                .push(payload);
            self.entered.send_modify(|count| *count += 1);
            let mut gate = self.send_gate.subscribe();
            while !*gate.borrow() {
                gate.changed()
                    .await
                    .map_err(|_| "Fake response gate closed")?;
            }
            self.finished.send_modify(|count| *count += 1);
            Ok(())
        })
    }

    fn close(&self) -> ProviderFuture<'_, TestResult> {
        Box::pin(async move {
            self.closes.fetch_add(1, Ordering::Relaxed);
            if self.close_error {
                Err("Fake Provider close failed".into())
            } else {
                Ok(())
            }
        })
    }
}

struct Fixture {
    route: OwnedProviderRoute,
    ingress: RouteIngress,
    io: ProviderDatagramIo,
    fake: Arc<FakeProvider>,
}

impl Fixture {
    fn new(binding: RouteBinding, close_error: bool) -> Result<Self, String> {
        let fake = Arc::new(FakeProvider::new(binding.clone(), close_error));
        let (route, ingress, io) = OwnedProviderRoute::start(binding, fake.clone())?;
        Ok(Self {
            route,
            ingress,
            io,
            fake,
        })
    }

    async fn cleanup(&mut self) -> TestResult {
        self.fake.release();
        // Production shutdown has its own finite bound and keeps its handles
        // across cancellation. All case assertions run only after this join.
        let report = self.route.shutdown_local().await;
        require(
            report.local_joined,
            "Fixture cleanup did not join its owned jobs",
        )
    }

    fn packet(&self, payload: Vec<u8>) -> Event {
        Event::SessionDatagram {
            session_id: self.route.binding().provider_session_id.clone(),
            payload,
        }
    }

    fn acknowledge(
        &self,
        request: RouteStopRequest,
        joined: bool,
        input_released: bool,
    ) -> TestResult {
        let binding = self.route.binding();
        self.ingress.peer_stopped(
            &binding.provider,
            &binding.stream.remote_account,
            &binding.remote_device,
            &binding.remote_instance,
            RouteStopAck {
                request,
                joined,
                input_released,
            },
        )
    }
}

async fn with_fixture<F>(close_error: bool, body: F) -> TestResult
where
    F: for<'a> FnOnce(&'a mut Fixture) -> CaseFuture<'a>,
{
    let mut fixture = Fixture::new(binding(), close_error)?;
    let result = body(&mut fixture).await;
    let cleanup = fixture.cleanup().await;
    include_cleanup(result, cleanup)
}

#[tokio::test]
async fn fake_packets_preserve_bytes_and_maximum_datagram_boundary() -> TestResult {
    with_fixture(false, |fixture| {
        Box::pin(async move {
            let packet: Vec<u8> = (0..MAX_PROVIDER_DATAGRAM_BYTES)
                .map(|i| (i % 251) as u8)
                .collect();
            fixture
                .io
                .outbound
                .try_send(packet.clone())
                .map_err(|_| "Outgoing queue unexpectedly full")?;
            FakeProvider::wait_count(&fixture.fake.finished, 1).await?;
            require(
                fixture
                    .fake
                    .sent
                    .lock()
                    .map_err(|_| "Fake log poisoned")?
                    .as_slice()
                    == std::slice::from_ref(&packet),
                "Outgoing datagram bytes changed",
            )?;
            let event = fixture.packet(packet.clone());
            require(
                fixture
                    .ingress
                    .event(&fixture.route.binding().provider, &event)
                    == IngressResult::Accepted,
                "Maximum-size inbound packet was rejected",
            )?;
            let received = tokio::time::timeout(TEST_WAIT, fixture.io.inbound.recv())
                .await
                .map_err(|_| "Inbound packet wait timed out")?
                .ok_or("Inbound queue closed")?;
            require(received == packet, "Inbound datagram bytes changed")?;
            let report = fixture.route.shutdown_local().await;
            require(
                report.stats.completed_sends == 1 && report.stats.received_packets == 1,
                "Actual packet completion counters did not match",
            )?;
            require(
                report.local_joined && !report.peer_stop_acknowledged && report.cleanup_pending,
                "Local completion falsely implied peer completion",
            )
        })
    })
    .await
}

#[tokio::test]
async fn stale_account_generation_endpoint_and_session_cannot_deliver_packets() -> TestResult {
    with_fixture(false, |fixture| {
        Box::pin(async move {
            let bound = fixture.route.binding().clone();
            let event = fixture.packet(vec![7, 8]);
            let mut contexts = vec![bound.provider.clone(); 4];
            contexts[0].account_id = "replaced-account".into();
            contexts[1].generation += 1;
            contexts[2].endpoint.token = "f".repeat(64);
            contexts[3].endpoint.port += 1;
            for context in contexts {
                require(
                    fixture.ingress.event(&context, &event) == IngressResult::StaleContext,
                    "Replaced Provider context delivered a packet",
                )?;
            }
            let unrelated = Event::SessionDatagram {
                session_id: "other-session".into(),
                payload: vec![9],
            };
            require(
                fixture.ingress.event(&bound.provider, &unrelated) == IngressResult::Unrelated,
                "Unrelated session was admitted",
            )?;
            require(
                fixture.io.inbound.try_recv().is_err()
                    && fixture.route.stats().received_packets == 0,
                "Rejected packets reached the transport",
            )?;
            require(
                fixture.ingress.event(&bound.provider, &event) == IngressResult::Accepted,
                "Stale events damaged the still-current route",
            )
        })
    })
    .await
}

#[tokio::test]
async fn inbound_queue_is_bounded_and_drops_whole_new_packets() -> TestResult {
    with_fixture(false, |fixture| {
        Box::pin(async move {
            for index in 0..PACKET_QUEUE {
                require(
                    fixture.ingress.event(
                        &fixture.route.binding().provider,
                        &fixture.packet(vec![index as u8]),
                    ) == IngressResult::Accepted,
                    "Bounded queue filled too early",
                )?;
            }
            require(
                fixture.ingress.event(
                    &fixture.route.binding().provider,
                    &fixture.packet(vec![255]),
                ) == IngressResult::Dropped,
                "Overflow packet was not reported as dropped",
            )?;
            for index in 0..PACKET_QUEUE {
                let packet = fixture
                    .io
                    .inbound
                    .try_recv()
                    .map_err(|_| "Queued packet disappeared")?;
                require(
                    packet == vec![index as u8],
                    "Overflow changed prior packet order or contents",
                )?;
            }
            require(
                fixture.io.inbound.try_recv().is_err(),
                "Overflow exceeded queue capacity",
            )?;
            require(
                fixture.route.stats().dropped_inbound_packets == 1,
                "Packet loss counter was missing",
            )
        })
    })
    .await
}

#[tokio::test]
async fn cancelling_shutdown_retains_inflight_send_and_closes_once() -> TestResult {
    with_fixture(false, |fixture| {
        Box::pin(async move {
            fixture.fake.send_gate.send_replace(false);
            fixture
                .io
                .outbound
                .try_send(vec![1, 2, 3])
                .map_err(|_| "Send admission failed")?;
            FakeProvider::wait_count(&fixture.fake.entered, 1).await?;
            let cancelled =
                tokio::time::timeout(Duration::from_millis(20), fixture.route.shutdown_local())
                    .await;
            require(
                cancelled.is_err(),
                "Shutdown returned while the send response was still held",
            )?;
            require(
                !fixture.route.snapshot().local_joined,
                "Cancelled wait claimed a completed join",
            )?;
            require(
                fixture.fake.closes.load(Ordering::Relaxed) == 0,
                "Close raced an unfinished send",
            )?;
            fixture.fake.release();
            let report = fixture.route.shutdown_local().await;
            require(
                report.local_joined && report.provider_close_acknowledged,
                "Retry did not join both workers",
            )?;
            require(
                report.stats.completed_sends == 1 && report.stats.uncertain_sends == 0,
                "The completed in-flight send lost its result",
            )?;
            fixture.route.shutdown_local().await;
            require(
                fixture.fake.closes.load(Ordering::Relaxed) == 1,
                "Shutdown retried an already completed close",
            )
        })
    })
    .await
}

#[tokio::test]
async fn simultaneous_stops_join_locally_before_any_peer_ack() -> TestResult {
    let mut left = Fixture::new(binding(), false)?;
    let right_binding = reverse_binding(left.route.binding());
    let mut right = match Fixture::new(right_binding, false) {
        Ok(value) => value,
        Err(error) => {
            return include_cleanup(Err(error), left.cleanup().await);
        }
    };
    let result: TestResult = async {
        let left_request = left.route.stop_request()?;
        let right_request = right.route.stop_request()?;
        let (left_report, right_report) = tokio::time::timeout(TEST_WAIT, async {
            tokio::join!(left.route.shutdown_local(), right.route.shutdown_local())
        })
        .await
        .map_err(|_| "Simultaneous local joins waited for peer acknowledgements")?;
        require(
            left_report.local_joined && right_report.local_joined,
            "Both local workers must join",
        )?;
        require(
            !left_report.peer_stop_acknowledged && !right_report.peer_stop_acknowledged,
            "Local joins invented peer acknowledgements",
        )?;
        let left_binding = left.route.binding().clone();
        let right_binding = right.route.binding().clone();
        let ack_for_left = right.route.stopped_reply(
            &right_binding.provider,
            &left_binding.stream.local_account,
            &left_binding.local_device,
            &left_binding.local_instance,
            left_request,
            true,
            true,
        )?;
        let ack_for_right = left.route.stopped_reply(
            &left_binding.provider,
            &right_binding.stream.local_account,
            &right_binding.local_device,
            &right_binding.local_instance,
            right_request,
            true,
            true,
        )?;
        left.ingress.peer_stopped(
            &left_binding.provider,
            &right_binding.stream.local_account,
            &right_binding.local_device,
            &right_binding.local_instance,
            ack_for_left,
        )?;
        right.ingress.peer_stopped(
            &right_binding.provider,
            &left_binding.stream.local_account,
            &left_binding.local_device,
            &left_binding.local_instance,
            ack_for_right,
        )?;
        let (left_report, right_report) =
            tokio::join!(left.route.wait_peer_stop(), right.route.wait_peer_stop());
        require(
            !left_report.cleanup_pending && !right_report.cleanup_pending,
            "Matched completed peer reports did not finish cleanup",
        )
    }
    .await;
    let left_cleanup = left.cleanup().await;
    let right_cleanup = right.cleanup().await;
    include_cleanup(include_cleanup(result, left_cleanup), right_cleanup)
}

#[tokio::test]
async fn lost_peer_ack_remains_unconfirmed_after_actual_bounded_wait() -> TestResult {
    with_fixture(false, |fixture| {
        Box::pin(async move {
            fixture.route.stop_request()?;
            fixture.route.shutdown_local().await;
            let report =
                tokio::time::timeout(PEER_ACK_BOUND + TEST_WAIT, fixture.route.wait_peer_stop())
                    .await
                    .map_err(|_| "Peer acknowledgement wait exceeded its own bound")?;
            require(
                report.local_joined && report.provider_close_acknowledged,
                "Missing peer reply lost completed local cleanup",
            )?;
            require(
                !report.peer_stop_acknowledged && !report.peer_joined && report.cleanup_pending,
                "Lost peer reply was treated as remote completion",
            )?;
            require(
                report
                    .errors
                    .iter()
                    .any(|error| error.contains("acknowledgement is unavailable")),
                "Lost acknowledgement did not retain its failure",
            )
        })
    })
    .await
}

#[tokio::test]
async fn conflicting_ack_cannot_overwrite_original_peer_cleanup_failure() -> TestResult {
    with_fixture(false, |fixture| {
        Box::pin(async move {
            let request = fixture.route.stop_request()?;
            fixture.route.shutdown_local().await;
            fixture.acknowledge(request.clone(), false, false)?;
            require(
                fixture.acknowledge(request.clone(), true, true).is_err(),
                "Conflicting reply overwrote the first cleanup failure",
            )?;
            fixture.acknowledge(request, false, false)?;
            let report = fixture.route.wait_peer_stop().await;
            require(
                report.peer_stop_acknowledged && !report.peer_joined && !report.peer_input_released,
                "Original negative peer result was lost",
            )?;
            require(
                report.cleanup_pending && report.errors.len() >= 2,
                "Peer cleanup debt was hidden",
            )
        })
    })
    .await
}

#[tokio::test]
async fn peer_ack_requires_exact_requested_nonce_and_current_peer_instance() -> TestResult {
    with_fixture(false, |fixture| {
        Box::pin(async move {
            let request = fixture.route.stop_request()?;
            let bound = fixture.route.binding().clone();
            let mut altered = request.clone();
            altered.nonce = "f".repeat(64);
            require(
                fixture.acknowledge(altered, true, true).is_err(),
                "Unrequested nonce was accepted",
            )?;
            let ack = RouteStopAck {
                request: request.clone(),
                joined: true,
                input_released: true,
            };
            require(
                fixture
                    .ingress
                    .peer_stopped(
                        &bound.provider,
                        &bound.stream.remote_account,
                        &bound.remote_device,
                        &"f".repeat(64),
                        ack,
                    )
                    .is_err(),
                "Replaced remote instance was accepted",
            )?;
            fixture.acknowledge(request, true, true)?;
            fixture.route.shutdown_local().await;
            require(
                !fixture.route.wait_peer_stop().await.cleanup_pending,
                "Valid bound reply was rejected",
            )
        })
    })
    .await
}

#[tokio::test]
async fn close_failure_is_joined_but_not_a_successful_provider_close() -> TestResult {
    with_fixture(true, |fixture| {
        Box::pin(async move {
            let request = fixture.route.stop_request()?;
            let report = fixture.route.shutdown_local().await;
            require(
                report.local_joined && !report.provider_close_acknowledged,
                "Worker join and Provider close success were conflated",
            )?;
            fixture.acknowledge(request, true, true)?;
            let report = fixture.route.wait_peer_stop().await;
            require(
                report.cleanup_pending
                    && report
                        .errors
                        .iter()
                        .any(|error| error == "Fake Provider close failed"),
                "A close failure disappeared after peer acknowledgement",
            )?;
            require(
                fixture.fake.closes.load(Ordering::Relaxed) == 1,
                "Close failure was silently replayed",
            )
        })
    })
    .await
}

#[tokio::test]
async fn unexpected_session_failure_survives_all_completed_cleanup_steps() -> TestResult {
    with_fixture(false, |fixture| {
        Box::pin(async move {
            let request = fixture.route.stop_request()?;
            let bound = fixture.route.binding().clone();
            let closed = Event::SessionChanged(session(&bound, SessionStatus::Closed));
            require(
                fixture.ingress.event(&bound.provider, &closed) == IngressResult::Closed,
                "Unexpected session closure was ignored",
            )?;
            fixture.route.shutdown_local().await;
            fixture.acknowledge(request, true, true)?;
            let report = fixture.route.wait_peer_stop().await;
            require(
                report.local_joined && report.peer_stop_acknowledged,
                "Completed cleanup was not retained",
            )?;
            require(
                report
                    .errors
                    .iter()
                    .any(|error| error == "Provider media session closed"),
                "The original session failure disappeared after successful cleanup",
            )
        })
    })
    .await
}

#[tokio::test]
async fn expected_local_session_close_does_not_invent_a_failure() -> TestResult {
    with_fixture(false, |fixture| {
        Box::pin(async move {
            let request = fixture.route.stop_request()?;
            let bound = fixture.route.binding().clone();
            fixture.route.shutdown_local().await;
            let closed = Event::SessionChanged(session(&bound, SessionStatus::Closed));
            fixture.ingress.event(&bound.provider, &closed);
            fixture.acknowledge(request, true, true)?;
            let report = fixture.route.wait_peer_stop().await;
            require(
                report.errors.is_empty(),
                "Orderly local closure created an error",
            )?;
            require(
                !report.cleanup_pending,
                "Orderly local closure retained invented cleanup debt",
            )
        })
    })
    .await
}

#[tokio::test]
async fn expected_receiver_close_preserves_queued_outbound_packets() -> TestResult {
    with_fixture(false, |fixture| {
        Box::pin(async move {
            fixture.fake.send_gate.send_replace(false);
            fixture
                .io
                .outbound
                .try_send(vec![1])
                .map_err(|_| "First packet admission failed")?;
            FakeProvider::wait_count(&fixture.fake.entered, 1).await?;
            fixture
                .io
                .outbound
                .try_send(vec![2])
                .map_err(|_| "Second packet admission failed")?;
            fixture.route.prepare_media_stop();
            let bound = fixture.route.binding().clone();
            let final_inbound = fixture.packet(vec![3]);
            require(
                fixture.ingress.event(&bound.provider, &final_inbound) == IngressResult::Accepted,
                "Preparing media stop blocked the final inbound release acknowledgement",
            )?;
            require(
                fixture
                    .io
                    .inbound
                    .try_recv()
                    .map_err(|_| "Final inbound packet missing")?
                    == vec![3],
                "Final inbound packet changed before transport closure",
            )?;
            let (replacement_outbound, _) = mpsc::channel(1);
            drop(std::mem::replace(
                &mut fixture.io.outbound,
                replacement_outbound,
            ));
            let (_, replacement_inbound) = mpsc::channel(1);
            drop(std::mem::replace(
                &mut fixture.io.inbound,
                replacement_inbound,
            ));
            require(
                fixture
                    .ingress
                    .event(&bound.provider, &fixture.packet(vec![4]))
                    == IngressResult::Closed,
                "Late packet after expected receiver closure was not closed",
            )?;
            fixture.fake.release();
            FakeProvider::wait_count(&fixture.fake.finished, 2).await?;
            let report = fixture.route.shutdown_local().await;
            require(
                report.stats.completed_sends == 2,
                "Late inbound packet discarded a queued final outbound packet",
            )?;
            require(
                report.errors.is_empty(),
                "Expected transport closure invented a route failure",
            )
        })
    })
    .await
}

#[tokio::test]
async fn unmarked_receiver_closure_retains_a_failure() -> TestResult {
    with_fixture(false, |fixture| {
        Box::pin(async move {
            let bound = fixture.route.binding().clone();
            let (_, replacement) = mpsc::channel(1);
            drop(std::mem::replace(&mut fixture.io.inbound, replacement));
            require(
                fixture
                    .ingress
                    .event(&bound.provider, &fixture.packet(vec![1]))
                    == IngressResult::Closed,
                "Unexpected transport receiver closure was ignored",
            )?;
            let report = fixture.route.shutdown_local().await;
            require(
                report
                    .errors
                    .iter()
                    .any(|error| error == "Provider media receiver closed"),
                "Unexpected receiver closure failure was lost",
            )
        })
    })
    .await
}

#[tokio::test]
async fn peer_terminal_intent_preserves_final_packets_and_does_not_claim_cleanup() -> TestResult {
    with_fixture(false, |fixture| {
        Box::pin(async move {
            let bound = fixture.route.binding().clone();
            fixture.io.peer_stop_intent.mark();
            let closed = Event::SessionChanged(session(&bound, SessionStatus::Closed));
            require(
                fixture.ingress.event(&bound.provider, &closed) == IngressResult::ExpectedPeerClose,
                "Validated peer intent did not classify its exact Closed record",
            )?;
            require(
                fixture
                    .ingress
                    .event(&bound.provider, &fixture.packet(vec![3]))
                    == IngressResult::Accepted,
                "Peer intent blocked the final inbound confirmation",
            )?;
            require(
                tokio::time::timeout(TEST_WAIT, fixture.io.inbound.recv())
                    .await
                    .map_err(|_| "Final inbound packet did not arrive")?
                    == Some(vec![3]),
                "Final inbound packet changed",
            )?;
            fixture
                .io
                .outbound
                .try_send(vec![4])
                .map_err(|_| "Peer intent closed outbound")?;
            FakeProvider::wait_count(&fixture.fake.finished, 1).await?;
            require(
                fixture
                    .fake
                    .sent
                    .lock()
                    .map_err(|_| "Fake log poisoned")?
                    .as_slice()
                    == [vec![4]],
                "Peer intent lost the final outbound packet",
            )?;
            let request = fixture.route.stop_request()?;
            let reply = fixture.route.stopped_reply(
                &bound.provider,
                &bound.stream.remote_account,
                &bound.remote_device,
                &bound.remote_instance,
                request,
                false,
                false,
            )?;
            require(
                !reply.joined && !reply.input_released,
                "Intent fabricated positive Stop ACK",
            )?;
            let report = fixture.route.shutdown_local().await;
            require(
                report.errors.is_empty() && !report.peer_stop_acknowledged,
                "Intent fabricated peer completion",
            )
        })
    })
    .await
}

#[tokio::test]
async fn peer_terminal_intent_rejects_changed_closed_binding_and_rejected_status() -> TestResult {
    for changed_binding in [true, false] {
        with_fixture(false, |fixture| {
            Box::pin(async move {
                let bound = fixture.route.binding().clone();
                fixture.io.peer_stop_intent.mark();
                let mut record = session(
                    &bound,
                    if changed_binding {
                        SessionStatus::Closed
                    } else {
                        SessionStatus::Rejected
                    },
                );
                if changed_binding {
                    record.metadata.insert("route_nonce".into(), "f".repeat(64));
                }
                require(
                    fixture
                        .ingress
                        .event(&bound.provider, &Event::SessionChanged(record))
                        == IngressResult::Closed,
                    "Terminal intent exempted an invalid terminal record",
                )?;
                let report = fixture.route.shutdown_local().await;
                require(
                    report
                        .errors
                        .iter()
                        .any(|e| e == "Provider media session closed"),
                    "Invalid terminal failure disappeared",
                )
            })
        })
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn peer_terminal_intent_never_clears_an_earlier_abrupt_session_failure() -> TestResult {
    with_fixture(false, |fixture| {
        Box::pin(async move {
            let bound = fixture.route.binding().clone();
            let closed = Event::SessionChanged(session(&bound, SessionStatus::Closed));
            require(
                fixture.ingress.event(&bound.provider, &closed) == IngressResult::Closed,
                "Abrupt closure was ignored",
            )?;
            fixture.io.peer_stop_intent.mark();
            require(
                fixture.ingress.event(&bound.provider, &closed) == IngressResult::ExpectedPeerClose,
                "Later intent did not classify exact duplicate",
            )?;
            let report = fixture.route.shutdown_local().await;
            require(
                report
                    .errors
                    .iter()
                    .any(|e| e == "Provider media session closed"),
                "Later terminal intent erased the original failure",
            )
        })
    })
    .await
}
