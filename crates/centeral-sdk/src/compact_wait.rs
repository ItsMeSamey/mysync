use crate::protocol::{Event, EventRecord, Request, Response};
use base64::{Engine as _, display::Base64Display, engine::general_purpose::STANDARD};
use serde::de::{Error as _, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

#[derive(Deserialize, Serialize)]
pub(crate) struct WireEnvelope {
    pub token: String,
    pub app_id: String,
    pub request: Request,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub accept_events_compact_v1: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub offer_session_write_compact_v1: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub offer_guarded_session_write_compact_v1: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub offer_native_folder_actions_v1: bool,
}

pub(crate) struct WireResponse<'a> {
    pub response: &'a Response,
    pub compact: bool,
}

#[derive(Serialize)]
#[serde(tag = "result", content = "data", rename_all = "snake_case")]
enum CompactResponse<'a> {
    EventsCompactV1(Records<'a>),
}

struct Records<'a>(&'a [EventRecord]);

impl Serialize for Records<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|row| WireRecord {
            sequence: row.sequence,
            created_at: row.created_at,
            item: match &row.event {
                Event::SessionData {
                    session_id,
                    payload,
                } => Item::SessionData {
                    session_id: session_id.as_str(),
                    payload: Encoded(payload),
                },
                event => Item::Event(event),
            },
        }))
    }
}

impl Serialize for WireResponse<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.compact
            && let Response::Events(rows) = self.response
            && compact_fits_legacy(rows)
        {
            CompactResponse::EventsCompactV1(Records(rows)).serialize(serializer)
        } else {
            self.response.serialize(serializer)
        }
    }
}

// The compact envelope adds 11 bytes and wrapping an unchanged event adds 9.
// For SessionData the compact skeleton (with empty payload) is 6 bytes shorter.
// For n > 0, decimal JSON adds at least 2*n-1 bytes over [], while base64
// adds 4*ceil(n/3) over "". Thus each reliable row saves at least floor(n/2).
// Charge the wrapper cost to every row to keep this estimate conservative.
fn compact_fits_legacy(rows: &[EventRecord]) -> bool {
    if rows.len() > MAX_COMPACT_ROWS {
        return false;
    }
    let savings = rows.iter().fold(0usize, |savings, row| match &row.event {
        Event::SessionData { payload, .. } => savings.saturating_add(payload.len() / 2),
        _ => savings,
    });
    savings >= 11 + 9 * rows.len()
}

#[derive(Serialize, Deserialize)]
struct WireRecord<T> {
    sequence: u64,
    created_at: u64,
    item: T,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Item<E, S, P> {
    Event(E),
    SessionData { session_id: S, payload: P },
}

struct Encoded<'a>(&'a [u8]);
impl Serialize for Encoded<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&Base64Display::new(self.0, &STANDARD))
    }
}

const MAX_COMPACT_ROWS: usize = 1000;
struct CompactRows(Vec<EventRecord>);
impl<'de> Deserialize<'de> for CompactRows {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RowsVisitor;
        impl<'de> Visitor<'de> for RowsVisitor {
            type Value = CompactRows;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a bounded array of compact event records")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<CompactRows, A::Error> {
                let mut rows = Vec::new();
                while let Some(row) =
                    sequence.next_element::<WireRecord<Item<Event, String, String>>>()?
                {
                    if rows.len() == MAX_COMPACT_ROWS {
                        return Err(A::Error::custom("too many compact event records"));
                    }
                    let event = match row.item {
                        Item::Event(Event::SessionData { .. }) => {
                            return Err(A::Error::custom("invalid compact session data"));
                        }
                        Item::Event(event) => event,
                        Item::SessionData {
                            session_id,
                            payload,
                        } => Event::SessionData {
                            session_id,
                            // The existing framing reader bounds the entire JSON to 16 MiB.
                            payload: STANDARD
                                .decode(payload)
                                .map_err(|_| A::Error::custom("invalid compact payload"))?,
                        },
                    };
                    rows.push(EventRecord {
                        sequence: row.sequence,
                        created_at: row.created_at,
                        event,
                    });
                }
                Ok(CompactRows(rows))
            }
        }
        deserializer.deserialize_seq(RowsVisitor)
    }
}

#[derive(Deserialize)]
#[serde(tag = "result", content = "data", rename_all = "snake_case")]
enum WaitReply {
    Events(Vec<EventRecord>),
    EventsCompactV1(CompactRows),
    Error { code: String, message: String },
}
impl WaitReply {
    pub fn into_response(self) -> Response {
        match self {
            Self::Events(rows) | Self::EventsCompactV1(CompactRows(rows)) => Response::Events(rows),
            Self::Error { code, message } => Response::Error { code, message },
        }
    }
}

// A custom handler can return another valid public variant. Recover that variant
// locally so the caller's original type-only protocol diagnostic is preserved.
pub(crate) fn decode_reply(bytes: &[u8]) -> crate::Result<Response> {
    match serde_json::from_slice::<WaitReply>(bytes) {
        Ok(wait) => Ok(wait.into_response()),
        Err(error) => serde_json::from_slice::<Response>(bytes).map_err(|_| error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Envelope;

    #[test]
    fn one_wait_request_is_accepted_by_both_envelopes() {
        let old = Envelope {
            app_id: "app".into(),
            token: "fixture".into(),
            request: Request::WaitEvents {
                after_sequence: 37,
                limit: 64,
                timeout_ms: 250,
            },
        };
        let original = serde_json::to_vec(&old).unwrap();
        let mut wire: WireEnvelope = serde_json::from_slice(&original).unwrap();
        assert!(!wire.accept_events_compact_v1);
        assert_eq!(serde_json::to_vec(&wire).unwrap(), original);
        wire.accept_events_compact_v1 = true;
        let legacy: Envelope = serde_json::from_slice(&serde_json::to_vec(&wire).unwrap()).unwrap();
        assert_eq!(serde_json::to_vec(&legacy).unwrap(), original);
    }

    #[tokio::test]
    async fn authenticated_wait_negotiates_once_and_preserves_legacy_and_error_paths() {
        use crate::framing::{read_json, write_json};
        use crate::{Client, Endpoint, Handler, Server};
        use serde_json::Value;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use std::time::Duration;
        use tokio::net::{TcpListener, TcpStream};

        struct Fixture {
            calls: Arc<AtomicUsize>,
            row: EventRecord,
        }
        impl Handler for Fixture {
            async fn handle(&self, app: &str, request: Request) -> Response {
                assert_eq!(app, "compact.test");
                assert!(matches!(
                    request,
                    Request::WaitEvents {
                        after_sequence: 10,
                        limit: 5,
                        timeout_ms: 100
                    }
                ));
                if self.calls.fetch_add(1, Ordering::SeqCst) == 3 {
                    return Response::Value(Some(b"private-data".to_vec()));
                }
                Response::Events(vec![self.row.clone()])
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("endpoint.json");
        let row = EventRecord {
            sequence: 11,
            created_at: 79,
            event: Event::SessionData {
                session_id: "a".into(),
                payload: vec![255; 1024],
            },
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let server = Server::bind(
            &path,
            Fixture {
                calls: calls.clone(),
                row: row.clone(),
            },
        )
        .await
        .unwrap();
        let endpoint: Endpoint = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server_task = tokio::spawn(server.run_until(async {
            let _ = stopped.await;
        }));
        let relay = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let client = Client::from_pinned_endpoint(
            "compact.test",
            Endpoint {
                port: relay.local_addr().unwrap().port(),
                token: endpoint.token.clone(),
            },
        )
        .unwrap();
        // Observe the actual public Client and Server wire in both directions.
        // The third call passes through the old envelope decoder, which forgets the opt-in.
        let capture = async {
            for (index, tag) in ["events", "events_compact_v1", "events", "value"]
                .into_iter()
                .enumerate()
            {
                let (mut source, _) = relay.accept().await.unwrap();
                let envelope: Value = read_json(&mut source).await.unwrap();
                assert_eq!(
                    envelope.get("accept_events_compact_v1").map(Value::as_bool),
                    (index != 0).then_some(Some(true))
                );
                let mut provider = TcpStream::connect(("127.0.0.1", endpoint.port))
                    .await
                    .unwrap();
                if index == 2 {
                    let legacy: Envelope = serde_json::from_value(envelope).unwrap();
                    write_json(&mut provider, &legacy).await.unwrap();
                } else {
                    write_json(&mut provider, &envelope).await.unwrap();
                }
                let reply: Value = read_json(&mut provider).await.unwrap();
                assert_eq!(reply["result"], tag);
                write_json(&mut source, &reply).await.unwrap();
            }
        };
        let exercise = async {
            let timeout = Duration::from_millis(100);
            let expected = vec![row];
            assert_eq!(client.wait_events(10, 5, timeout).await.unwrap(), expected);
            for _ in 0..2 {
                assert_eq!(
                    client.wait_events_compact(10, 5, timeout).await.unwrap(),
                    expected
                );
            }
            let error = client
                .wait_events_compact(10, 5, timeout)
                .await
                .unwrap_err();
            assert!(
                matches!(error, crate::Error::Protocol(message) if message == "unexpected response type: value")
            );
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(capture, exercise);
        })
        .await
        .unwrap();
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), server_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn mixed_response_at_legacy_frame_limit_stays_admissible() {
        const LIMIT: usize = 16 * 1024 * 1024;
        let response = |tag: String| {
            Response::Events(vec![
                EventRecord {
                    sequence: 1,
                    created_at: 3,
                    event: Event::SessionData {
                        session_id: "x".into(),
                        payload: vec![0],
                    },
                },
                EventRecord {
                    sequence: 2,
                    created_at: 4,
                    event: Event::NotificationDelivered { tag: Some(tag) },
                },
            ])
        };
        let overhead = serde_json::to_vec(&response(String::new())).unwrap().len();
        let mixed = response("a".repeat(LIMIT - overhead));
        let Response::Events(rows) = &mixed else {
            unreachable!()
        };
        assert!(!compact_fits_legacy(rows));
        assert!(
            serde_json::to_vec(&CompactResponse::EventsCompactV1(Records(rows)))
                .unwrap()
                .len()
                > LIMIT
        );
        let wire = WireResponse {
            response: &mixed,
            compact: true,
        };
        let bytes = serde_json::to_vec(&wire).unwrap();
        assert_eq!(bytes.len(), LIMIT);
        assert_eq!(serde_json::from_slice::<Response>(&bytes).unwrap(), mixed);
        drop(bytes);
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(LIMIT));
        crate::framing::write_json_with_budget(&mut tokio::io::sink(), &wire, &budget)
            .await
            .unwrap();
        assert_eq!(budget.available_permits(), LIMIT);
    }

    #[test]
    fn compact_and_original_replies_deliver_identical_records_and_errors() {
        let events = Response::Events(vec![
            EventRecord {
                sequence: 38,
                created_at: 91,
                event: Event::SessionData {
                    session_id: "a".into(),
                    payload: [0, 127, 255].repeat(32),
                },
            },
            EventRecord {
                sequence: 45,
                created_at: 92,
                event: Event::NotificationDelivered {
                    tag: Some("café".into()),
                },
            },
            EventRecord {
                sequence: 49,
                created_at: 93,
                event: Event::SessionDatagram {
                    session_id: "b".into(),
                    payload: vec![255],
                },
            },
        ]);
        for response in [
            events,
            Response::Events(vec![]),
            Response::Error {
                code: "authentication".into(),
                message: "invalid endpoint token".into(),
            },
        ] {
            let legacy_bytes = serde_json::to_vec(&response).unwrap();
            for compact in [false, true] {
                let bytes = serde_json::to_vec(&WireResponse {
                    response: &response,
                    compact,
                })
                .unwrap();
                if !compact
                    || matches!(response, Response::Error { .. })
                    || matches!(&response, Response::Events(rows) if rows.is_empty())
                {
                    assert_eq!(bytes, legacy_bytes);
                }
                if compact && matches!(&response, Response::Events(rows) if !rows.is_empty()) {
                    assert!(std::str::from_utf8(&bytes).unwrap().contains("AH//"));
                    let invalid = String::from_utf8(bytes.clone())
                        .unwrap()
                        .replace("AH//", "!!");
                    assert!(serde_json::from_str::<WaitReply>(&invalid).is_err());
                }
                assert_eq!(
                    serde_json::from_slice::<WaitReply>(&bytes)
                        .unwrap()
                        .into_response(),
                    response
                );
            }
        }
    }
}
