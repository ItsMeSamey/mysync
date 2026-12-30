//! Private candidate: socket ownership for persistent TCP tunnel children.
//!
//! Intended as a sibling of `service::controlled_io`. The coordinator must bind
//! every wire event to its authenticated peer, transport generation, session and
//! generic-socket mode. This module neither admits peers nor opens destinations.
//! Its joined result confirms only this socket's local pumps, not a remote process
//! or the peer's socket. No integration or runtime qualification is implied.

use super::controlled_io::{self, WireData};
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};

pub(super) const WIRE_QUEUE_CAPACITY: usize = 2;
pub(super) const WINDOW_WIRE_QUEUE_CAPACITY: usize = 2 * controlled_io::MAX_TCP_WINDOW;
const MAX_ERROR_BYTES: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SocketJoin {
    pub(super) local_joined: bool,
    pub(super) cancelled: bool,
    pub(super) io_error: Option<String>,
}

impl SocketJoin {
    fn joined(cancelled: bool, io_error: Option<String>) -> Self {
        Self {
            local_joined: true,
            cancelled,
            io_error: io_error.map(bounded_error),
        }
    }

    /// A peer-reported result still needs the coordinator's exact-session check.
    /// Joining proves resource closure, not successful data transfer. Callers
    /// must separately inspect cancellation and the retained I/O error.
    pub(super) fn confirms_join(&self) -> bool {
        self.local_joined
    }
}

fn bounded_error(mut error: String) -> String {
    if error.len() > MAX_ERROR_BYTES {
        let mut end = MAX_ERROR_BYTES;
        while !error.is_char_boundary(end) {
            end -= 1;
        }
        error.truncate(end);
    }
    error
}

async fn stop_requested(stop: &mut watch::Receiver<bool>) {
    loop {
        if *stop.borrow() {
            return;
        }
        if stop.changed().await.is_err() {
            return;
        }
    }
}

/// Own one accepted/connected TCP socket until both directions finish or stop.
///
/// Half-close is handled by the existing sequenced Payload/Consumed/EOF pumps:
/// receiving EOF shuts down only the socket's write half after preceding bytes
/// are consumed. The reverse direction can continue producing a delayed reply.
/// A cancelled stop owner is a stop request. The pump future is always awaited
/// after propagating stop; this adapter never detaches or aborts a worker task.
/// Dropping this entire future is not a joined result and the coordinator must
/// retain and await it during listener shutdown.
#[cfg(test)]
pub(super) async fn run(
    socket: TcpStream,
    incoming: mpsc::Receiver<WireData>,
    outgoing: mpsc::Sender<WireData>,
    stop: watch::Receiver<bool>,
) -> SocketJoin {
    run_window(socket, incoming, outgoing, stop, 1, WIRE_QUEUE_CAPACITY).await
}

fn valid_window(window:usize,queue_capacity:usize,incoming:usize,outgoing:usize)->bool{
    (1..=controlled_io::MAX_TCP_WINDOW).contains(&window)
        && (WIRE_QUEUE_CAPACITY..=WINDOW_WIRE_QUEUE_CAPACITY).contains(&queue_capacity)
        && queue_capacity>=2*window && incoming<=queue_capacity && outgoing<=queue_capacity
}
async fn coordinate_window<F,Fut>(mut stop:watch::Receiver<bool>,pumps:F)->SocketJoin
where F:FnOnce(watch::Receiver<bool>)->Fut,
    Fut:std::future::Future<Output=Result<controlled_io::PumpOutcome,String>>{
    let (cancelled,result)={
        let (abort,aborted)=watch::channel(*stop.borrow());
        let pumps=pumps(aborted);tokio::pin!(pumps);
        tokio::select!{biased;
            _=stop_requested(&mut stop)=>{abort.send_replace(true);(true,pumps.await)},
            result=&mut pumps=>(*stop.borrow(),result),
        }
    };
    let io_error=match result{Ok(outcome)=>outcome.write_error,Err(error)=>Some(error)};
    SocketJoin::joined(cancelled,io_error)
}
pub(super) async fn run_window(
    socket: TcpStream,
    incoming: mpsc::Receiver<WireData>,
    outgoing: mpsc::Sender<WireData>,
    stop: watch::Receiver<bool>,
    window: usize,
    queue_capacity: usize,
) -> SocketJoin {
    if !valid_window(window,queue_capacity,incoming.max_capacity(),outgoing.max_capacity()){
        drop(socket);drop(incoming);drop(outgoing);
        return SocketJoin::joined(false,Some("TCP socket coordinator queue exceeds its bound".into()));
    }
    coordinate_window(stop,|aborted|controlled_io::run_window(socket,incoming,outgoing,aborted,window)).await
}
pub(super) async fn run_duplex_window<S>(
    socket:S,incoming:mpsc::Receiver<WireData>,
    outgoing:mpsc::Sender<WireData>,stop:watch::Receiver<bool>,window:usize,queue_capacity:usize,
)->SocketJoin
where S:AsyncRead+AsyncWrite+Unpin
{
    if !valid_window(window,queue_capacity,incoming.max_capacity(),outgoing.max_capacity()){
        drop(socket);drop(incoming);drop(outgoing);
        return SocketJoin::joined(false,Some("TCP socket coordinator queue exceeds its bound".into()));
    }
    coordinate_window(stop,|aborted|controlled_io::run_duplex_window(socket,incoming,outgoing,aborted,window)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::task::JoinSet;

    async fn bounded<F: Future>(work: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(5), work)
            .await
            .expect("owned TCP-v2 socket scenario timed out")
    }

    async fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let (connected, accepted) = tokio::join!(TcpStream::connect(address), listener.accept());
        (connected.unwrap(), accepted.unwrap().0)
    }

    async fn delayed_response_scenario(seed: u8) {
        let (mut client, source) = tcp_pair().await;
        let (destination, mut server) = tcp_pair().await;
        let (source_out, destination_in) = mpsc::channel(WIRE_QUEUE_CAPACITY);
        let (destination_out, source_in) = mpsc::channel(WIRE_QUEUE_CAPACITY);
        // The coordinator retains each route until both socket owners report
        // Joined. One local pump finishing is not loss of the peer route.
        let _source_route = source_out.clone();
        let _destination_route = destination_out.clone();
        let (_stop_source, stopped_source) = watch::channel(false);
        let (_stop_destination, stopped_destination) = watch::channel(false);
        let mut pumps = JoinSet::new();
        pumps.spawn(run(source, source_in, source_out, stopped_source));
        pumps.spawn(run(
            destination,
            destination_in,
            destination_out,
            stopped_destination,
        ));

        let request = vec![seed; controlled_io::MAX_PAYLOAD_BYTES * 2 + 17];
        let response = vec![seed.wrapping_add(1); controlled_io::MAX_PAYLOAD_BYTES + 41];
        let expected_request = request.clone();
        let sent_response = response.clone();
        let (observed_eof, eof) = tokio::sync::oneshot::channel();
        let (release_response, response_released) = tokio::sync::oneshot::channel();
        let mut servers = JoinSet::new();
        servers.spawn(async move {
            let mut actual = Vec::new();
            server.read_to_end(&mut actual).await.unwrap();
            assert_eq!(actual, expected_request);
            observed_eof.send(()).unwrap();
            response_released.await.unwrap();
            server.write_all(&sent_response).await.unwrap();
            server.shutdown().await.unwrap();
        });
        client.write_all(&request).await.unwrap();
        client.shutdown().await.unwrap();
        eof.await.unwrap();
        // The destination has observed the request's FIN, yet neither core may
        // finish before the server produces its still-open response direction.
        assert!(pumps.try_join_next().is_none());
        release_response.send(()).unwrap();
        let mut actual = Vec::new();
        client.read_to_end(&mut actual).await.unwrap();
        assert_eq!(actual, response);
        servers.join_next().await.unwrap().unwrap();
        assert!(servers.join_next().await.is_none());
        let mut joined = 0;
        while let Some(result) = pumps.join_next().await {
            let outcome = result.unwrap();
            assert!(outcome.confirms_join(), "{outcome:?}");
            assert!(outcome.io_error.is_none(), "{outcome:?}");
            assert!(!outcome.cancelled);
            joined += 1;
        }
        assert_eq!(joined, 2);
    }

    #[tokio::test]
    async fn shutdown_write_keeps_delayed_response_and_both_cores_join() {
        bounded(delayed_response_scenario(17)).await;
    }

    #[tokio::test]
    async fn independent_pairs_keep_payloads_and_eof_separate() {
        bounded(async {
            tokio::join!(
                delayed_response_scenario(43),
                delayed_response_scenario(137)
            );
        })
        .await;
    }

    #[tokio::test]
    async fn cancellation_joins_while_payload_waits_for_consumption() {
        bounded(async {
            let (mut client, source) = tcp_pair().await;
            let (_incoming, incoming) = mpsc::channel(WIRE_QUEUE_CAPACITY);
            let (outgoing, mut observed) = mpsc::channel(WIRE_QUEUE_CAPACITY);
            let (stop, stopped) = watch::channel(false);
            let mut pumps = JoinSet::new();
            pumps.spawn(run(source, incoming, outgoing, stopped));
            client.write_all(b"owned pending payload").await.unwrap();
            match observed.recv().await.unwrap() {
                WireData::Payload { sequence: 1, bytes } => {
                    assert_eq!(bytes, b"owned pending payload");
                }
                other => panic!("unexpected first frame: {other:?}"),
            }
            // Deliberately withhold Consumed: stop must not wait for that ACK.
            stop.send_replace(true);
            let outcome = pumps.join_next().await.unwrap().unwrap();
            assert!(outcome.confirms_join());
            assert!(outcome.io_error.is_none(), "{outcome:?}");
            assert!(outcome.cancelled);
            assert!(pumps.join_next().await.is_none());
            let mut tail = Vec::new();
            client.read_to_end(&mut tail).await.unwrap();
            assert!(tail.is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn dropping_stop_owner_joins_idle_socket() {
        bounded(async {
            let (mut client, source) = tcp_pair().await;
            let (_incoming, incoming) = mpsc::channel(WIRE_QUEUE_CAPACITY);
            let (outgoing, _observed) = mpsc::channel(WIRE_QUEUE_CAPACITY);
            let (stop, stopped) = watch::channel(false);
            let mut pumps = JoinSet::new();
            pumps.spawn(run(source, incoming, outgoing, stopped));
            drop(stop);
            let outcome = pumps.join_next().await.unwrap().unwrap();
            assert!(outcome.confirms_join());
            assert!(outcome.io_error.is_none(), "{outcome:?}");
            assert!(outcome.cancelled);
            assert!(pumps.join_next().await.is_none());
            assert_eq!(client.read(&mut [0; 1]).await.unwrap(), 0);
        })
        .await;
    }

    #[tokio::test]
    async fn failed_incoming_route_still_joins_and_closes_socket() {
        bounded(async {
            let (mut client, source) = tcp_pair().await;
            let (incoming_owner, incoming) = mpsc::channel(WIRE_QUEUE_CAPACITY);
            let (outgoing, _observed) = mpsc::channel(WIRE_QUEUE_CAPACITY);
            let (_stop_owner, stopped) = watch::channel(false);
            drop(incoming_owner);
            let outcome = run(source, incoming, outgoing, stopped).await;
            assert!(outcome.local_joined);
            assert!(outcome.confirms_join());
            assert!(!outcome.cancelled);
            assert_eq!(
                outcome.io_error.as_deref(),
                Some("controlled stream route closed before its pumps settled")
            );
            // No spawned pump exists and the peer sees EOF: an I/O failure has
            // not retained the owned socket or converted to dataflow success.
            assert_eq!(client.read(&mut [0; 1]).await.unwrap(), 0);
        })
        .await;
    }

    // This is an actual OS AF_UNIX stream pair, not fabricated Read/Write
    // callbacks. It verifies a future locally owned PFD can use the same
    // bounded sequenced pump; it grants no Android or peer authority.
    #[cfg(unix)]
    #[tokio::test]
    async fn owned_unix_pair_window_half_close_and_delayed_reply() {
        use tokio::net::UnixStream;
        bounded(async {
            let (mut client, source)=UnixStream::pair().unwrap();
            let (destination, mut server)=UnixStream::pair().unwrap();
            let capacity=WINDOW_WIRE_QUEUE_CAPACITY;
            let window=controlled_io::MAX_TCP_WINDOW;
            let (source_out,destination_in)=mpsc::channel(capacity);
            let (destination_out,source_in)=mpsc::channel(capacity);
            let _source_route=source_out.clone();
            let _destination_route=destination_out.clone();
            let (_stop_source,stopped_source)=watch::channel(false);
            let (_stop_destination,stopped_destination)=watch::channel(false);
            let mut pumps=JoinSet::new();
            pumps.spawn(run_duplex_window(source,source_in,source_out,stopped_source,window,capacity));
            pumps.spawn(run_duplex_window(destination,destination_in,destination_out,stopped_destination,window,capacity));
            let request=vec![19;controlled_io::MAX_PAYLOAD_BYTES*2+17];
            let response=vec![83;controlled_io::MAX_PAYLOAD_BYTES+41];
            let expected_request=request.clone();
            let expected_response=response.clone();
            let (finished_write,observed_write)=tokio::sync::oneshot::channel();
            let (release_response,allow_response)=tokio::sync::oneshot::channel();
            let server=tokio::spawn(async move {
                let mut actual=Vec::new();
                server.read_to_end(&mut actual).await.unwrap();
                assert_eq!(actual,expected_request);
                finished_write.send(()).unwrap();
                allow_response.await.unwrap();
                server.write_all(&response).await.unwrap();
                server.shutdown().await.unwrap();
            });
            client.write_all(&request).await.unwrap();
            client.shutdown().await.unwrap();
            observed_write.await.unwrap();
            assert!(pumps.try_join_next().is_none());
            release_response.send(()).unwrap();
            let mut actual=Vec::new();
            client.read_to_end(&mut actual).await.unwrap();
            assert_eq!(actual,expected_response);
            server.await.unwrap();
            for _ in 0..2 {
                let outcome=pumps.join_next().await.unwrap().unwrap();
                assert!(outcome.confirms_join()&&!outcome.cancelled&&outcome.io_error.is_none(),"{outcome:?}");
            }
            assert!(pumps.join_next().await.is_none());
        }).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn owned_unix_pair_cancel_does_not_wait_for_consumption() {
        use tokio::net::UnixStream;
        bounded(async {
            let (mut client,source)=UnixStream::pair().unwrap();
            let (_incoming,incoming)=mpsc::channel(WIRE_QUEUE_CAPACITY);
            let (outgoing,mut observed)=mpsc::channel(WIRE_QUEUE_CAPACITY);
            let (stop,stopped)=watch::channel(false);
            let task=tokio::spawn(run_duplex_window(source,incoming,outgoing,stopped,1,WIRE_QUEUE_CAPACITY));
            client.write_all(b"owned pending descriptor payload").await.unwrap();
            match observed.recv().await.unwrap(){
                WireData::Payload{sequence:1,bytes}=>assert_eq!(bytes,b"owned pending descriptor payload"),
                _=>panic!("first descriptor frame is not payload"),
            }
            stop.send_replace(true);
            let outcome=task.await.unwrap();
            assert!(outcome.confirms_join()&&outcome.cancelled&&outcome.io_error.is_none(),"{outcome:?}");
            assert_eq!(client.read(&mut [0;1]).await.unwrap(),0);
        }).await;
    }

    #[test]
    fn io_error_is_utf8_bounded_without_erasing_join_proof() {
        let outcome = SocketJoin::joined(false, Some("€".repeat(MAX_ERROR_BYTES)));
        assert!(outcome.confirms_join());
        let error = outcome.io_error.unwrap();
        assert_eq!(error.len(), MAX_ERROR_BYTES - MAX_ERROR_BYTES % 3);
        assert_eq!(error, "€".repeat(MAX_ERROR_BYTES / 3));
    }

    #[test]
    fn socket_wire_events_do_not_decode_terminal_readiness_or_cleanup() {
        use super::super::tcp_v2_bridge::WireEvent;
        for terminal in [
            r#"{"kind":"ready","controlled_host":true}"#,
            r#"{"kind":"settled","cleanup":{"cancelled":false,"ownership":"may_have_started","error":null}}"#,
            r#"{"kind":"socket_ready","controlled_host":true}"#,
        ] {
            assert!(serde_json::from_str::<WireEvent>(terminal).is_err());
        }
        let ready = serde_json::to_string(&WireEvent::Ready { window: None }).unwrap();
        assert_eq!(ready, r#"{"kind":"ready"}"#);
        let joined = SocketJoin::joined(true, None);
        let encoded = serde_json::to_string(&WireEvent::Joined {
            outcome: joined.clone(),
        })
        .unwrap();
        match serde_json::from_str::<WireEvent>(&encoded).unwrap() {
            WireEvent::Joined { outcome } => assert_eq!(outcome, joined),
            other => panic!("unexpected socket event: {other:?}"),
        }
        assert!(!encoded.contains("ownership"));
        assert!(encoded.contains("\"io_error\":null"));
        let rejection = WireEvent::Rejected {
            reason: super::super::tcp_v2_bridge::RejectKind::Denied,
            message: "owned fixture denied".into(),
            outcome: SocketJoin::joined(false, None),
        };
        let rejection = serde_json::to_value(rejection).unwrap();
        assert_eq!(rejection["kind"], "rejected");
        assert_eq!(rejection["reason"], "denied");
        assert!(matches!(
            serde_json::from_value::<WireEvent>(rejection).unwrap(),
            WireEvent::Rejected {
                reason: super::super::tcp_v2_bridge::RejectKind::Denied,
                ..
            }
        ));
    }
}
