#![forbid(unsafe_code)]

// These tests use an in-process fake Provider. They do not establish SDK socket,
// peer transport, native capture, or physical input behavior.
use super::*;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct FakeFactory {
    opens: AtomicUsize,
    accepts: AtomicUsize,
    connects: AtomicUsize,
    closed: Mutex<Vec<RouteBinding>>,
}

impl RouteSessionFactory for FakeFactory {
    fn open<'a>(
        &'a self,
        _binding: &'a RouteBinding,
    ) -> ProviderFuture<'a, Result<SessionRecord, String>> {
        Box::pin(async move {
            self.opens.fetch_add(1, Ordering::SeqCst);
            Err("fake Provider open reply lost after possible creation".into())
        })
    }

    fn accept<'a>(&'a self, binding: &'a RouteBinding) -> ProviderFuture<'a, Result<(), String>> {
        Box::pin(async move {
            binding.validate()?;
            self.accepts.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }

    fn connect<'a>(
        &'a self,
        _binding: RouteBinding,
        _record: SessionRecord,
    ) -> ProviderFuture<'a, Result<Arc<dyn DatagramProvider>, String>> {
        Box::pin(async move {
            self.connects.fetch_add(1, Ordering::SeqCst);
            Err("fake test does not start media".into())
        })
    }

    fn close<'a>(&'a self, binding: &'a RouteBinding) -> ProviderFuture<'a, Result<(), String>> {
        Box::pin(async move {
            binding.validate()?;
            self.closed
                .lock()
                .map_err(|_| "fake close ledger poisoned".to_owned())?
                .push(binding.clone());
            Ok(())
        })
    }
}

struct Fixture {
    owner: ControllerRoute,
    factory: Arc<FakeFactory>,
    published: watch::Receiver<Option<RouteDispatch>>,
    // Keep the unused outbox receiver alive. These setup-only tests never create
    // a media route or send Ready/Stop, so no outbox worker is spawned.
    _outbound: mpsc::Receiver<Outbound>,
}

fn scope(hosting: bool) -> RouteScope {
    RouteScope {
        provider: ProviderContext {
            account_id: "a".repeat(64),
            generation: 7,
            endpoint: centeral_sdk::Endpoint {
                port: 1,
                token: "e".repeat(64),
            },
        },
        stream: StreamBinding {
            local_account: "a".repeat(64),
            remote_account: "b".repeat(64),
            session_id: "c".repeat(64),
            generation: 11,
        },
        local_device: "local-device".into(),
        remote_device: "remote-device".into(),
        local_instance: "d".repeat(64),
        remote_instance: "f".repeat(64),
        hosting,
    }
}

fn fixture(hosting: bool) -> Fixture {
    let scope = scope(hosting);
    let factory = Arc::new(FakeFactory::default());
    let (critical, outbound) = mpsc::channel(8);
    let (publisher, published) = watch::channel(None);
    let outbox = RouteOutbox::new(critical, scope.clone());
    let owner = ControllerRoute::start(scope, factory.clone(), outbox, publisher).unwrap();
    Fixture {
        owner,
        factory,
        published,
        _outbound: outbound,
    }
}

fn peer(scope: &RouteScope) -> ReplyBinding {
    ReplyBinding {
        account: scope.stream.remote_account.clone(),
        device_id: scope.remote_device.clone(),
        instance: scope.remote_instance.clone(),
    }
}

fn requested(binding: &RouteBinding) -> ProviderRouteSignal {
    ProviderRouteSignal::Requested {
        stream_id: binding.stream.session_id.clone(),
        generation: binding.stream.generation,
        provider_session_id: binding.provider_session_id.clone(),
        nonce: binding.route_nonce.clone(),
    }
}

fn record(binding: &RouteBinding) -> SessionRecord {
    SessionRecord {
        id: binding.provider_session_id.clone(),
        owner_app: APP_ID.into(),
        target: binding.expected_target(),
        protocol: ROUTE_PROTOCOL.into(),
        transport: SessionTransport::Datagram,
        status: SessionStatus::Requested,
        metadata: binding.metadata(),
        created_at: 1,
    }
}

async fn observe_open_error(owner: &mut ControllerRoute) -> Result<String, String> {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match owner.poll().await {
                Err(error) => return error,
                Ok(()) => tokio::task::yield_now().await,
            }
        }
    })
    .await
    .map_err(|_| "fake open worker did not finish".into())
}

async fn close_local(owner: &mut ControllerRoute) -> Result<RouteCloseReport, String> {
    close_fixture(owner, true, true).await
}

async fn close_fixture(
    owner: &mut ControllerRoute,
    media_joined: bool,
    input_released: bool,
) -> Result<RouteCloseReport, String> {
    let result = tokio::time::timeout(
        Duration::from_secs(8),
        owner.close(media_joined, input_released),
    )
    .await
    .map_err(|_| "fake route cleanup did not finish".to_owned());
    if let Some(job) = owner.operation.as_mut() {
        // These are only the pure, in-process fake requests above. Preserve a
        // timeout as a test failure, but join even the failing fixture's task.
        if tokio::time::timeout(Duration::from_secs(2), &mut *job)
            .await
            .is_err()
        {
            job.abort();
            let _ = job.await;
        }
        owner.operation.take();
        return Err(result.err().unwrap_or_else(|| {
            "fake route close returned while its operation was still owned".into()
        }));
    }
    result
}

#[tokio::test]
async fn stale_stop_scope_is_rejected_and_exact_known_session_closes() {
    let mut fixture = fixture(false);
    let binding = fixture
        .owner
        .scope
        .binding("known-session".into(), "1".repeat(64));
    let peer = peer(&fixture.owner.scope);
    let admitted = fixture.owner.signal(&peer, &requested(&binding));
    let stop = RouteStopRequest {
        stream_id: binding.stream.session_id.clone(),
        generation: binding.stream.generation,
        provider_session_id: binding.provider_session_id.clone(),
        nonce: "2".repeat(64),
    };
    let mut stale_generation = stop.clone();
    stale_generation.generation += 1;
    let generation_rejected = fixture
        .owner
        .signal(
            &peer,
            &ProviderRouteSignal::Stop {
                request: stale_generation,
            },
        )
        .is_err();
    let mut stale_session = stop.clone();
    stale_session.provider_session_id = "older-session".into();
    let session_rejected = fixture
        .owner
        .signal(
            &peer,
            &ProviderRouteSignal::Stop {
                request: stale_session,
            },
        )
        .is_err();
    let mut stale_peer = peer.clone();
    stale_peer.instance = "3".repeat(64);
    let peer_rejected = fixture
        .owner
        .signal(
            &stale_peer,
            &ProviderRouteSignal::Stop {
                request: stop.clone(),
            },
        )
        .is_err();
    let exact_accepted = fixture
        .owner
        .signal(&peer, &ProviderRouteSignal::Stop { request: stop })
        .is_ok();
    let report = close_local(&mut fixture.owner).await;
    let closed = fixture.factory.closed.lock().unwrap().clone();

    assert!(admitted.is_ok());
    assert!(generation_rejected && session_rejected && peer_rejected);
    assert!(exact_accepted);
    let report = report.unwrap();
    assert!(report.local_joined && report.provider_close_acknowledged);
    assert!(!report.cleanup_pending);
    assert!(!report.peer_stop_acknowledged, "no peer-stop handshake ran");
    assert_eq!(closed.len(), 1);
    assert!(closed[0].matches_binding(&binding));
    assert_eq!(fixture.factory.opens.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.factory.connects.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn early_record_waits_for_authenticated_request_before_acceptance() {
    let mut fixture = fixture(false);
    let binding = fixture
        .owner
        .scope
        .binding("incoming-session".into(), "4".repeat(64));
    let peer = peer(&fixture.owner.scope);
    let early = fixture
        .owner
        .event(&Event::SessionRequested(record(&binding)));
    let polled = fixture.owner.poll().await;
    let accepts_before_signal = fixture.factory.accepts.load(Ordering::SeqCst);
    let premature_io = fixture.owner.take_ready_io().is_some();
    let admitted = fixture.owner.signal(&peer, &requested(&binding));
    // Close must join the already-admitted Accept request, then close only its
    // exact session. It must not fabricate an Open record or start media.
    let report = close_local(&mut fixture.owner).await;
    let closed = fixture.factory.closed.lock().unwrap().clone();

    assert!(early.is_ok() && polled.is_ok() && admitted.is_ok());
    assert_eq!(accepts_before_signal, 0);
    assert!(!premature_io);
    assert_eq!(fixture.factory.accepts.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.factory.connects.load(Ordering::SeqCst), 0);
    let report = report.unwrap();
    assert!(report.local_joined && report.provider_close_acknowledged);
    assert!(!report.cleanup_pending);
    assert_eq!(closed.len(), 1);
    assert!(closed[0].matches_binding(&binding));
}

#[tokio::test]
async fn lost_open_reply_reconciles_only_the_late_exact_record() {
    let mut fixture = fixture(true);
    let open_error = observe_open_error(&mut fixture.owner).await;
    let mut binding = fixture.owner.binding.as_ref().unwrap().clone();
    binding.provider_session_id = "late-created-session".into();
    let exact = record(&binding);
    let mut unrelated = exact.clone();
    unrelated.id = "unrelated-session".into();
    unrelated
        .metadata
        .insert("route_nonce".into(), "5".repeat(64));
    let dispatch = fixture.published.borrow().clone().unwrap();
    let observations = async move {
        tokio::task::yield_now().await;
        let unrelated_forwarded = !dispatch.consume(&Event::SessionRequested(unrelated));
        tokio::task::yield_now().await;
        let exact_forwarded = !dispatch.consume(&Event::SessionRequested(exact));
        (unrelated_forwarded, exact_forwarded)
    };
    let (report, observed) = tokio::join!(close_local(&mut fixture.owner), observations);
    let closed = fixture.factory.closed.lock().unwrap().clone();

    assert!(open_error.unwrap().contains("open reply lost"));
    assert_eq!(observed, (true, true));
    let report = report.unwrap();
    assert!(report.local_joined && report.provider_close_acknowledged);
    assert!(!report.cleanup_pending);
    assert_eq!(closed.len(), 1);
    assert!(closed[0].matches_binding(&binding));
    assert_eq!(fixture.factory.opens.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.factory.accepts.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.factory.connects.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn lost_open_reply_with_only_unrelated_record_remains_unconfirmed() {
    let mut fixture = fixture(true);
    let open_error = observe_open_error(&mut fixture.owner).await;
    let mut binding = fixture.owner.binding.as_ref().unwrap().clone();
    binding.provider_session_id = "other-created-session".into();
    let mut unrelated = record(&binding);
    unrelated
        .metadata
        .insert("recipient_device".into(), "another-device".into());
    let dispatch = fixture.published.borrow().clone().unwrap();
    let forwarded = !dispatch.consume(&Event::SessionRequested(unrelated));
    let report = close_local(&mut fixture.owner).await;
    let closed = fixture.factory.closed.lock().unwrap().clone();

    assert!(open_error.is_ok());
    assert!(forwarded);
    let report = report.unwrap();
    assert!(
        report.local_joined,
        "the owned Open worker actually returned"
    );
    assert!(!report.provider_close_acknowledged);
    assert!(report.cleanup_pending);
    assert!(
        report
            .errors
            .iter()
            .any(|error| error.contains("creation remains unconfirmed"))
    );
    assert!(closed.is_empty(), "never close an unrelated session");
    assert_eq!(
        fixture.factory.opens.load(Ordering::SeqCst),
        1,
        "no blind Open retry"
    );
}

#[tokio::test]
async fn known_session_closure_preserves_negative_media_or_input_cleanup() {
    for (media_joined, input_released) in [(false, true), (true, false)] {
        let mut fixture = fixture(false);
        let binding = fixture
            .owner
            .scope
            .binding("known-debt-session".into(), "6".repeat(64));
        let admitted = fixture
            .owner
            .signal(&peer(&fixture.owner.scope), &requested(&binding));
        let report = close_fixture(&mut fixture.owner, media_joined, input_released).await;
        let closed = fixture.factory.closed.lock().unwrap().clone();

        assert!(admitted.is_ok());
        let report = report.unwrap();
        assert!(report.local_joined && report.provider_close_acknowledged);
        assert!(report.cleanup_pending);
        assert_eq!(closed.len(), 1);
        assert!(closed[0].matches_binding(&binding));
    }
}

struct LateSetupProvider {
    binding: RouteBinding,
    closes: AtomicUsize,
}
impl DatagramProvider for LateSetupProvider {
    fn binding(&self) -> &RouteBinding {
        &self.binding
    }
    fn send_datagram(&self, _payload: Vec<u8>) -> ProviderFuture<'_, Result<(), String>> {
        Box::pin(async { Err("Late setup fixture must not send media".into()) })
    }
    fn close(&self) -> ProviderFuture<'_, Result<(), String>> {
        Box::pin(async {
            self.closes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

#[tokio::test]
async fn late_connected_relay_completion_keeps_cleanup_but_cannot_become_ready() {
    let mut fixture = fixture(false);
    let binding = fixture
        .owner
        .scope
        .binding("late-connected-session".into(), "1".repeat(64));
    let peer = peer(&fixture.owner.scope);
    let admitted = fixture.owner.signal(&peer, &requested(&binding));
    let ready = fixture.owner.signal(
        &peer,
        &ProviderRouteSignal::Ready {
            stream_id: binding.stream.session_id.clone(),
            generation: binding.stream.generation,
            provider_session_id: binding.provider_session_id.clone(),
            nonce: binding.route_nonce.clone(),
        },
    );
    fixture
        .owner
        .age_setup_for_test(SETUP_BOUND + Duration::from_secs(1));
    let provider = Arc::new(LateSetupProvider {
        binding,
        closes: AtomicUsize::new(0),
    });
    let completion = fixture
        .owner
        .completed(OperationResult::Connected(provider.clone()))
        .await;
    let ready_after_completion = fixture.owner.is_ready();
    let delivered = fixture.owner.take_ready_io().is_some();
    let retained = fixture.owner.route.is_some();
    // Only the labelled local outbox dispatch is acknowledged; no peer Stop ACK
    // is manufactured. Its absence must remain explicit in the close report.
    let (stop, mut receive) = oneshot::channel();
    let mut outbound = fixture._outbound;
    let outbox = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut receive => break,
                message = outbound.recv() => match message {
                    Some(mut message) => if let Some(reply) = message.completion.take() { let _ = reply.send(Ok(())); },
                    None => break,
                },
            }
        }
    });
    let report = close_local(&mut fixture.owner).await;
    let _ = stop.send(());
    let outbox_joined = outbox.await;
    assert!(admitted.is_ok() && ready.is_ok());
    assert!(completion.is_err_and(|error| error.contains("negotiation timed out")));
    assert!(!ready_after_completion && !delivered && retained);
    let report = report.expect("owned late relay local cleanup");
    assert!(report.local_joined && report.provider_close_acknowledged);
    assert!(report.cleanup_pending && !report.peer_stop_acknowledged);
    assert_eq!(provider.closes.load(Ordering::SeqCst), 1);
    assert!(outbox_joined.is_ok());
}
