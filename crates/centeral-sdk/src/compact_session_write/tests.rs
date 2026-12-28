use super::*;
use crate::framing::{read_json, read_message, read_message_with_budget, write_json};
use crate::protocol::Envelope;
use crate::{Client, Endpoint, Handler, Server};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, oneshot};

const APP: &str = "com.example.owned";
const SESSION: &str = "owned-session";
const TOKEN: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn verify_request(request: Request, expected_session: &str, expected_payload: &[u8]) {
    let Request::SessionWrite {
        session_id,
        payload,
    } = request
    else {
        panic!("not SessionWrite")
    };
    assert_eq!(session_id, expected_session);
    assert_eq!(payload, expected_payload);
}

fn legacy(payload: &[u8]) -> WireEnvelope {
    WireEnvelope {
        token: TOKEN.into(),
        app_id: APP.into(),
        request: Request::SessionWrite {
            session_id: SESSION.into(),
            payload: payload.to_vec(),
        },
        accept_events_compact_v1: false,
        offer_session_write_compact_v1: false,
        offer_guarded_session_write_compact_v1: false,
        offer_native_folder_actions_v1: false,
    }
}

#[tokio::test]
async fn raw_round_trip_boundaries_and_framing_budget() {
    for size in [MIN_PAYLOAD, MAX_PAYLOAD] {
        let payload: Vec<u8> = (0..size).map(|index| (index % 256) as u8).collect();
        let mut framed = Vec::new();
        write(&mut framed, TOKEN, APP, "owned.\"élan", &payload)
            .await
            .unwrap();
        let length = framed.len() - 4;
        let budget = Arc::new(Semaphore::new(length));
        let (body, permit) = read_message_with_budget(&mut framed.as_slice(), &budget)
            .await
            .unwrap();
        assert_eq!(budget.available_permits(), 0);
        let wire = decode(body).unwrap();
        assert!(wire.token == TOKEN);
        assert_eq!(wire.app_id, APP);
        verify_request(wire.request, "owned.\"élan", &payload);
        drop(permit);
        assert_eq!(budget.available_permits(), length);
        assert!(decode(framed[4..FIXED_HEADER].to_vec()).is_err());
        let mut bad = framed[4..].to_vec();
        bad[FIXED_HEADER] = 255;
        assert!(decode(bad).is_err());
    }
    assert!(!eligible(TOKEN, APP, SESSION, &vec![0; MAX_PAYLOAD + 1]));
    assert!(!eligible(TOKEN, APP, SESSION, &vec![0; MIN_PAYLOAD - 1]));
    assert!(!eligible(
        TOKEN,
        APP,
        &"x".repeat(256),
        &vec![0; MIN_PAYLOAD]
    ));
    let prefix = ((crate::framing::MAX_MESSAGE + 1) as u32).to_be_bytes();
    let mut oversize = prefix.as_slice();
    assert!(
        read_message_with_budget(&mut oversize, &Arc::new(Semaphore::new(1)))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn probe_falls_back_before_write_for_older_server() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint {
        port: listener.local_addr().unwrap().port(),
        token: TOKEN.into(),
    };
    let expected = vec![0xf3; MIN_PAYLOAD];
    let fixture = tokio::spawn(async move {
        let (mut invalid_probe, _) = listener.accept().await.unwrap();
        let envelope: Envelope = read_json(&mut invalid_probe).await.unwrap();
        assert!(matches!(envelope.request, Request::Ping));
        let duplicate = br#"{"result":"pong","result":"pong","session_write_compact_v1":true}"#;
        invalid_probe
            .write_u32(duplicate.len() as u32)
            .await
            .unwrap();
        invalid_probe.write_all(duplicate).await.unwrap();
        drop(invalid_probe);
        let (mut probe, _) = listener.accept().await.unwrap();
        let envelope: Envelope = read_json(&mut probe).await.unwrap();
        assert!(matches!(envelope.request, Request::Ping));
        write_json(&mut probe, &Response::Pong).await.unwrap();
        let (mut request, _) = listener.accept().await.unwrap();
        let body = read_message(&mut request).await.unwrap();
        assert!(!body.starts_with(MAGIC));
        let request_value: Envelope = serde_json::from_slice(&body).unwrap();
        verify_request(request_value.request, SESSION, &vec![0xf3; MIN_PAYLOAD]);
        write_json(&mut request, &Response::Applied).await.unwrap();
    });
    assert!(matches!(
        Client::connect_to_endpoint(APP, endpoint.clone()).await,
        Err(Error::Json(error)) if error.to_string().contains("duplicate field `result`")
    ));
    let client = Client::connect_to_endpoint(APP, endpoint).await.unwrap();
    client.session_write(SESSION, expected).await.unwrap();
    fixture.await.unwrap();
}

struct RecordingHandler(Arc<Mutex<Vec<(String, Request)>>>);
impl Handler for RecordingHandler {
    async fn handle(&self, app: &str, request: Request) -> Response {
        let deny =
            matches!(&request, Request::SessionWrite { session_id, .. } if session_id == "deny");
        self.0.lock().unwrap().push((app.into(), request));
        if deny {
            Response::Error {
                code: "denied".into(),
                message: "fixture denial".into(),
            }
        } else {
            Response::Applied
        }
    }
}

#[tokio::test]
async fn ordinary_handler_sees_only_authorized_writes_with_unchanged_outcomes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("endpoint.json");
    let record = Arc::new(Mutex::new(Vec::new()));
    let server = Server::bind(path.clone(), RecordingHandler(record.clone()))
        .await
        .unwrap();
    let endpoint: Endpoint = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let (stop, shutdown) = oneshot::channel();
    let running = tokio::spawn(server.run_until(async {
        let _ = shutdown.await;
    }));
    let mut old_probe = TcpStream::connect(("127.0.0.1", endpoint.port))
        .await
        .unwrap();
    write_json(
        &mut old_probe,
        &Envelope {
            token: endpoint.token.clone(),
            app_id: APP.into(),
            request: Request::Ping,
        },
    )
    .await
    .unwrap();
    let old_reply: serde_json::Value = read_json(&mut old_probe).await.unwrap();
    assert_eq!(old_reply, serde_json::to_value(Response::Pong).unwrap());
    drop(old_probe);
    let old = Client::from_pinned_endpoint(APP, endpoint.clone()).unwrap();
    let client = Client::connect_to_endpoint(APP, endpoint.clone())
        .await
        .unwrap();
    old.session_write(SESSION, vec![0x17; MIN_PAYLOAD])
        .await
        .unwrap();
    client
        .session_write(SESSION, vec![0xe7; MIN_PAYLOAD])
        .await
        .unwrap();
    client
        .session_write(SESSION, vec![0x91; MAX_PAYLOAD + 1])
        .await
        .unwrap();
    assert!(
        matches!(client.session_write("deny", vec![2; MIN_PAYLOAD]).await,
        Err(Error::Rejected { code, .. }) if code == "denied")
    );
    for (token, app, expected) in [
        (TOKEN, APP, "authentication"),
        (endpoint.token.as_str(), "", "app_id"),
    ] {
        let mut socket = TcpStream::connect(("127.0.0.1", endpoint.port))
            .await
            .unwrap();
        write(&mut socket, token, app, SESSION, &vec![1; MIN_PAYLOAD])
            .await
            .unwrap();
        let response: Response = read_json(&mut socket).await.unwrap();
        assert!(matches!(response, Response::Error { code, .. } if code == expected));
    }
    stop.send(()).unwrap();
    running.await.unwrap().unwrap();
    let writes = std::mem::take(&mut *record.lock().unwrap());
    assert_eq!(writes.len(), 4);
    for ((app, request), (session, byte, length)) in writes.into_iter().zip([
        (SESSION, 0x17, MIN_PAYLOAD),
        (SESSION, 0xe7, MIN_PAYLOAD),
        (SESSION, 0x91, MAX_PAYLOAD + 1),
        ("deny", 2, MIN_PAYLOAD),
    ]) {
        assert_eq!(app, APP);
        verify_request(request, session, &vec![byte; length]);
    }
}

#[tokio::test]
async fn lost_reply_does_not_replay_the_negotiated_write() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint {
        port: listener.local_addr().unwrap().port(),
        token: TOKEN.into(),
    };
    let fixture = tokio::spawn(async move {
        let (mut probe, _) = listener.accept().await.unwrap();
        let offer: WireEnvelope = read_json(&mut probe).await.unwrap();
        assert!(offer.offer_session_write_compact_v1 && matches!(offer.request, Request::Ping));
        let reply = Reply {
            ordinary: WireResponse {
                response: &Response::Pong,
                compact: false,
            },
            announce: true,
            announce_guarded: false,
        };
        write_json(&mut probe, &reply).await.unwrap();
        let (mut socket, _) = listener.accept().await.unwrap();
        let body = read_message(&mut socket).await.unwrap();
        assert!(body.starts_with(MAGIC));
        verify_request(
            decode(body).unwrap().request,
            SESSION,
            &vec![7; MIN_PAYLOAD],
        );
        drop(socket);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    });
    let client = Client::connect_to_endpoint(APP, endpoint).await.unwrap();
    assert!(
        client
            .session_write(SESSION, vec![7; MIN_PAYLOAD])
            .await
            .is_err()
    );
    fixture.await.unwrap();
}

#[tokio::test]
#[ignore = "isolated private codec measurement; run in a selected optimized SDK test slot"]
async fn measure_session_write_request_codecs() {
    let mut seed = 0x000b_4b39_1041_u64;
    let bytes: Vec<u8> = (0..2_097_409)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        })
        .collect();
    let size = crate::file_transfer::PREFERRED_CHUNK_BYTES;
    let chunks: Vec<_> = bytes
        .chunks(size)
        .enumerate()
        .map(|(index, data)| {
            crate::file_transfer::TransferFrame::Chunk {
                offset: (index * size) as u64,
                bytes: data.to_vec(),
            }
            .encode()
            .unwrap()
        })
        .collect();
    assert_eq!(chunks.len(), 33);
    let legacy_values: Vec<_> = chunks.iter().map(|chunk| legacy(chunk)).collect();
    let budget = Arc::new(Semaphore::new(crate::framing::MAX_MESSAGE));
    for round in 0..9 {
        for compact in [round % 2 != 0, round % 2 == 0] {
            let started = Instant::now();
            let mut frames = Vec::new();
            for (payload, ordinary) in chunks.iter().zip(&legacy_values) {
                let mut frame = Vec::new();
                if compact && payload.len() >= MIN_PAYLOAD {
                    write(&mut frame, TOKEN, APP, SESSION, payload)
                        .await
                        .unwrap();
                } else {
                    write_json(&mut frame, ordinary).await.unwrap();
                }
                frames.push(frame);
            }
            let encoded = Instant::now();
            let mut decoded = Vec::new();
            for frame in &frames {
                let (body, permit) = read_message_with_budget(&mut frame.as_slice(), &budget)
                    .await
                    .unwrap();
                decoded.push(decode(body).unwrap());
                drop(permit);
            }
            let finished = Instant::now();
            for (wire, payload) in decoded.into_iter().zip(&chunks) {
                assert!(wire.token == TOKEN && wire.app_id == APP);
                verify_request(wire.request, SESSION, payload);
            }
            if round >= 2 {
                println!(
                    "session_write mode={} round={} framed_bytes={} encode_ns={} decode_ns={}",
                    if compact { "raw" } else { "legacy" },
                    round,
                    frames.iter().map(Vec::len).sum::<usize>(),
                    (encoded - started).as_nanos(),
                    (finished - encoded).as_nanos()
                );
            }
        }
    }
}

fn guarded_context() -> SessionWriteContext {
    SessionWriteContext {
        provider_generation: "ab".repeat(16),
        local_policy_revision: Some(17),
        expected_account: "cd".repeat(32),
        expected_local_device: "ef".repeat(32),
        session_id: "owned-session".into(),
        session_created_at: 123,
        expected_peer_device: "12".repeat(32),
        expected_protocol: GUARDED_PROTOCOL.into(),
        expected_initiated_by_local: true,
        peer_transport_generation: 7,
    }
}

fn guarded_payload(size: usize) -> Vec<u8> {
    let mut payload = (0..size).map(|i| (i % 256) as u8).collect::<Vec<_>>();
    payload[..4].copy_from_slice(&((size - 4) as u32).to_be_bytes());
    payload
}

fn check_guarded(request: Request, context: &SessionWriteContext, payload: &[u8]) {
    let Request::SessionWriteIfCurrent {
        context: actual,
        payload: actual_payload,
    } = request
    else {
        panic!("guarded write must never become ordinary SessionWrite");
    };
    assert_eq!(actual, *context);
    assert_eq!(actual_payload, payload);
}

#[tokio::test]
async fn guarded_exact_roundtrip_and_bounds() {
    for size in [MIN_PAYLOAD, MAX_GUARDED_PAYLOAD] {
        let mut context = guarded_context();
        // Escaping a worst-case accepted session ID cannot overflow metadata.
        context.session_id = "\u{0001}".repeat(256);
        let payload = guarded_payload(size);
        let metadata = guarded_metadata(TOKEN, GUARDED_APP, &context, &payload).unwrap();
        assert!(metadata.len() <= MAX_CONTEXT_BYTES);
        let mut framed = Vec::new();
        write_guarded(&mut framed, TOKEN, GUARDED_APP, &metadata, &payload)
            .await
            .unwrap();
        assert_eq!(
            framed.len(),
            4 + GUARDED_HEADER + GUARDED_APP.len() + metadata.len() + size
        );
        let budget = Arc::new(Semaphore::new(framed.len() - 4));
        let (body, permit) = read_message_with_budget(&mut framed.as_slice(), &budget)
            .await
            .unwrap();
        assert_eq!(budget.available_permits(), 0);
        let envelope = decode(body).unwrap();
        assert_eq!(envelope.token, TOKEN);
        assert_eq!(envelope.app_id, GUARDED_APP);
        check_guarded(envelope.request, &context, &payload);
        drop(permit);
        assert_eq!(budget.available_permits(), framed.len() - 4);

        let raw = &framed[4..];
        assert!(decode(raw[..GUARDED_HEADER - 1].to_vec()).is_err());
        assert!(decode(raw[..raw.len() - 1].to_vec()).is_err());
        let mut trailing = raw.to_vec();
        trailing.push(0);
        assert!(decode(trailing).is_err());
        let mut wrong_length = raw.to_vec();
        let offset = GUARDED_MAGIC.len() + TOKEN_BYTES;
        wrong_length[offset + 4..offset + 8].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(decode(wrong_length).is_err());
        let mut wrong_app = raw.to_vec();
        wrong_app[GUARDED_HEADER] = b'x';
        assert!(decode(wrong_app).is_err());
        let mut bad_json = raw.to_vec();
        bad_json[GUARDED_HEADER + GUARDED_APP.len()] = b'[';
        assert!(decode(bad_json).is_err());
    }
    let context = guarded_context();
    assert!(
        guarded_metadata(
            TOKEN,
            GUARDED_APP,
            &context,
            &guarded_payload(MAX_GUARDED_PAYLOAD + 1)
        )
        .is_none()
    );
    assert!(
        guarded_metadata(
            TOKEN,
            GUARDED_APP,
            &context,
            &guarded_payload(MIN_PAYLOAD - 1)
        )
        .is_none()
    );
    assert!(guarded_metadata(TOKEN, APP, &context, &guarded_payload(MIN_PAYLOAD)).is_none());
    let mut malformed = guarded_payload(MIN_PAYLOAD);
    malformed[0] ^= 1;
    assert!(guarded_metadata(TOKEN, GUARDED_APP, &context, &malformed).is_none());
    let mut unknown = serde_json::to_value(&context).unwrap();
    unknown["unreviewed"] = true.into();
    let mut framed = Vec::new();
    write_guarded(
        &mut framed,
        TOKEN,
        GUARDED_APP,
        &serde_json::to_vec(&unknown).unwrap(),
        &guarded_payload(MIN_PAYLOAD),
    )
    .await
    .unwrap();
    assert!(decode(framed[4..].to_vec()).is_err());
    let mut wrong_type = serde_json::to_value(&context).unwrap();
    wrong_type["local_policy_revision"] = "17".into();
    let mut framed = Vec::new();
    write_guarded(
        &mut framed,
        TOKEN,
        GUARDED_APP,
        &serde_json::to_vec(&wrong_type).unwrap(),
        &guarded_payload(MIN_PAYLOAD),
    )
    .await
    .unwrap();
    assert!(decode(framed[4..].to_vec()).is_err());
}

#[tokio::test]
async fn guarded_capability_is_independent_and_no_replay_after_lost_reply() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint {
        port: listener.local_addr().unwrap().port(),
        token: TOKEN.into(),
    };
    let expected = guarded_context();
    let payload = guarded_payload(MIN_PAYLOAD);
    let fixture_context = expected.clone();
    let fixture_payload = payload.clone();
    let fixture = tokio::spawn(async move {
        for (unguarded, guarded) in [(false, false), (true, false), (false, true)] {
            let (mut probe, _) = listener.accept().await.unwrap();
            let offer: WireEnvelope = read_json(&mut probe).await.unwrap();
            assert!(
                offer.offer_session_write_compact_v1
                    && offer.offer_guarded_session_write_compact_v1
            );
            assert!(matches!(offer.request, Request::Ping));
            let reply = Reply {
                ordinary: WireResponse {
                    response: &Response::Pong,
                    compact: false,
                },
                announce: unguarded, // old capability alone must not admit CGW1
                announce_guarded: guarded,
            };
            write_json(&mut probe, &reply).await.unwrap();
            let (mut socket, _) = listener.accept().await.unwrap();
            let body = read_message(&mut socket).await.unwrap();
            assert_eq!(body.starts_with(GUARDED_MAGIC), guarded);
            assert!(!body.starts_with(MAGIC));
            let envelope = decode(body).unwrap();
            check_guarded(envelope.request, &fixture_context, &fixture_payload);
            if !guarded {
                write_json(&mut socket, &Response::Applied).await.unwrap();
            } // lose the exact current-capability write reply
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    });
    for _ in 0..2 {
        let old = Client::connect_to_endpoint(GUARDED_APP, endpoint.clone())
            .await
            .unwrap();
        old.session_write_if_current(expected.clone(), payload.clone())
            .await
            .unwrap();
    }
    let new = Client::connect_to_endpoint(GUARDED_APP, endpoint)
        .await
        .unwrap();
    assert!(
        new.session_write_if_current(expected, payload)
            .await
            .is_err()
    );
    fixture.await.unwrap();
}

struct GuardedRecordingHandler {
    expected: SessionWriteContext,
    recorded: Arc<Mutex<Vec<SessionWriteContext>>>,
}
impl Handler for GuardedRecordingHandler {
    async fn handle(&self, app: &str, request: Request) -> Response {
        let Request::SessionWriteIfCurrent { context, payload } = request else {
            panic!("unexpected unguarded request");
        };
        assert_eq!(app, GUARDED_APP);
        assert_eq!(payload, guarded_payload(MIN_PAYLOAD));
        self.recorded.lock().unwrap().push(context.clone());
        if self.expected == context {
            Response::Applied
        } else {
            Response::Error {
                code: "stale_context".into(),
                message: "fixture rejection".into(),
            }
        }
    }
}

#[tokio::test]
async fn guarded_server_uses_ordinary_auth_and_handler_with_unchanged_context() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("endpoint.json");
    let expected = guarded_context();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let server = Server::bind(
        path.clone(),
        GuardedRecordingHandler {
            expected: expected.clone(),
            recorded: recorded.clone(),
        },
    )
    .await
    .unwrap();
    let endpoint: Endpoint = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let (stop, shutdown) = oneshot::channel();
    let running = tokio::spawn(server.run_until(async {
        let _ = shutdown.await;
    }));
    let old = Client::from_pinned_endpoint(GUARDED_APP, endpoint.clone()).unwrap();
    let current = Client::connect_to_endpoint(GUARDED_APP, endpoint.clone())
        .await
        .unwrap();
    let payload = guarded_payload(MIN_PAYLOAD);
    let metadata = guarded_metadata(TOKEN, GUARDED_APP, &expected, &payload).unwrap();
    let mut unauthenticated = TcpStream::connect(("127.0.0.1", endpoint.port))
        .await
        .unwrap();
    write_guarded(
        &mut unauthenticated,
        TOKEN,
        GUARDED_APP,
        &metadata,
        &payload,
    )
    .await
    .unwrap();
    assert!(
        matches!(read_json::<_,Response>(&mut unauthenticated).await.unwrap(), Response::Error {code,..} if code=="authentication")
    );
    assert!(recorded.lock().unwrap().is_empty());
    drop(unauthenticated);

    let mut sent = Vec::new();
    for client in [&old, &current] {
        client
            .session_write_if_current(expected.clone(), payload.clone())
            .await
            .unwrap();
        sent.push(expected.clone());
        for i in 0..8 {
            let mut stale = expected.clone();
            match i {
                0 => stale.provider_generation.push('x'),
                1 => stale.local_policy_revision = Some(18),
                2 => stale.expected_initiated_by_local = false,
                3 => stale.session_id.push('x'),
                4 => stale.peer_transport_generation += 1,
                5 => stale.expected_account.push('x'),
                6 => stale.expected_local_device.push('x'),
                _ => stale.expected_peer_device.push('x'),
            }
            assert!(
                matches!(client.session_write_if_current(stale.clone(), payload.clone()).await,
                Err(Error::Rejected { code, .. }) if code=="stale_context")
            );
            sent.push(stale);
        }
    }
    stop.send(()).unwrap();
    running.await.unwrap().unwrap();
    assert_eq!(*recorded.lock().unwrap(), sent);
}

#[tokio::test]
async fn guarded_malformed_capability_cannot_admit_a_write() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint {
        port: listener.local_addr().unwrap().port(),
        token: TOKEN.into(),
    };
    let fixture = tokio::spawn(async move {
        for reply in [
            br#"{"result":"pong","guarded_session_write_compact_v1":"true"}"#.as_slice(),
            br#"{"result":"pong","guarded_session_write_compact_v1":false,"guarded_session_write_compact_v1":true}"#.as_slice(),
        ] {
            let (mut probe, _) = listener.accept().await.unwrap();
            let offer: WireEnvelope = read_json(&mut probe).await.unwrap();
            assert!(offer.offer_guarded_session_write_compact_v1);
            assert!(matches!(offer.request, Request::Ping));
            probe.write_u32(reply.len() as u32).await.unwrap();
            probe.write_all(reply).await.unwrap();
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    });
    for _ in 0..2 {
        assert!(matches!(
            Client::connect_to_endpoint(GUARDED_APP, endpoint.clone()).await,
            Err(Error::Json(_))
        ));
    }
    fixture.await.unwrap();
}

#[tokio::test]
async fn guarded_specific_frame_limit_rejects_before_body_or_permit() {
    use crate::framing::read_message_with_prefix_limit;
    let budget = Arc::new(Semaphore::new(1));
    let mut header = ((MAX_GUARDED_BODY + 1) as u32).to_be_bytes().to_vec();
    header.extend_from_slice(GUARDED_MAGIC);
    // No body bytes or sufficient permit are offered. A positive, immediate
    // rejection proves the guarded bound precedes both body read and allocation.
    let error = tokio::time::timeout(
        Duration::from_millis(100),
        read_message_with_prefix_limit(
            &mut header.as_slice(),
            &budget,
            Some((GUARDED_MAGIC, MAX_GUARDED_BODY)),
        ),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(matches!(error, Error::Protocol(message) if message.contains("frame limit")));
    assert_eq!(budget.available_permits(), 1);
}
