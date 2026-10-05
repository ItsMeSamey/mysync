#![deny(clippy::all)]

mod common;

use common::{create_bound_socket, create_connected_pair, create_runtime, with_timeout};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

const LOCALHOST: &str = "127.0.0.1:0";

fn addr() -> SocketAddr {
    LOCALHOST.parse().expect("parse localhost")
}

#[tokio::test]
async fn double_bind() {
    let _ = tracing_subscriber::fmt::try_init();

    with_timeout(Duration::from_secs(5), async {
        let rt = create_runtime();
        let socket = rt.create_socket().await.expect("create socket");
        socket.bind(addr()).await.expect("first bind");

        let bound_addr = socket.local_addr().await.expect("local_addr");
        let socket2 = rt.create_socket().await.expect("create socket2");
        let result = socket2.bind(bound_addr).await;
        assert!(result.is_err(), "second bind to same port should fail");
    })
    .await;
}

#[tokio::test]
async fn write_before_connect() {
    let _ = tracing_subscriber::fmt::try_init();

    with_timeout(Duration::from_secs(5), async {
        let rt = create_runtime();
        let stream = rt.create_stream(1).await.expect("create stream");
        let result = stream.write(b"should fail").await;
        assert!(result.is_err(), "write before connect should fail");
    })
    .await;
}

#[tokio::test]
async fn destroy_during_write() {
    let _ = tracing_subscriber::fmt::try_init();

    with_timeout(Duration::from_secs(10), async {
        let rt = create_runtime();
        let (stream_a, _stream_b, _socket_a, _socket_b) = create_connected_pair(&rt).await;

        stream_a.write(b"data before destroy").await.expect("write");
        stream_a.destroy().await.expect("destroy after write");
    })
    .await;
}

#[tokio::test]
async fn drop_runtime_with_active_streams() {
    let _ = tracing_subscriber::fmt::try_init();

    with_timeout(Duration::from_secs(5), async {
        let rt = create_runtime();
        let (stream_a, stream_b, socket_a, socket_b) = create_connected_pair(&rt).await;

        stream_a.write(b"active data").await.expect("write");

        // Drop runtime FIRST — while streams and sockets are still alive.
        drop(rt);
        drop(socket_a);
        drop(socket_b);
        drop(stream_a);
        drop(stream_b);
    })
    .await;
}

#[tokio::test]
async fn create_destroy_loop() {
    let _ = tracing_subscriber::fmt::try_init();

    with_timeout(Duration::from_secs(30), async {
        for _ in 0..100 {
            let rt = create_runtime();
            let socket = rt.create_socket().await.expect("create socket");
            socket.bind(addr()).await.expect("bind");

            let stream = rt.create_stream(1).await.expect("create stream");
            stream.destroy().await.expect("destroy");
            socket.close().await.expect("close");
            drop(rt);
        }
    })
    .await;
}

/// Connect to a port where no peer is listening. The write should eventually
/// fail with a timeout error after RTO retries are exhausted.
///
/// Drive Tokio's clock explicitly through the native udx timeout schedule.
/// udx-native 1.21.1 fires at ~1s, then at ~2s intervals, and closes when
/// `rtoCount` reaches 7 (~13s total).
#[tokio::test(start_paused = true)]
async fn connect_unreachable() {
    let rt = create_runtime();
    let (socket, _addr) = create_bound_socket(&rt).await;
    let stream = rt.create_stream(1).await.expect("create stream");

    // Connect to a port that nobody is listening on.
    let unreachable: SocketAddr = "127.0.0.1:1".parse().unwrap();
    stream
        .connect(&socket, 99, unreachable)
        .await
        .expect("connect sets state only, should not fail");

    let write_task = tokio::spawn(async move {
        stream.write(b"hello unreachable").await?;
        stream.flush().await
    });
    tokio::task::yield_now().await;

    // The first timeout is 1s; native libudx caps later RTOs at 2s and
    // keeps the stream alive through counter value 6.
    for seconds in [1, 2, 2, 2, 2, 2] {
        tokio::time::advance(Duration::from_secs(seconds)).await;
        tokio::task::yield_now().await;
        assert!(
            !write_task.is_finished(),
            "stream closed before native libudx RTO count 7"
        );
    }
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::task::yield_now().await;

    let result = write_task.await.expect("writer task");
    assert!(
        result.is_err(),
        "flush to unreachable addr should fail after RTO retries"
    );
}

#[tokio::test(start_paused = true)]
async fn rto_exhaustion_closes_async_read_and_close_receiver() {
    let rt = create_runtime();
    let (socket, _addr) = create_bound_socket(&rt).await;
    let stream = rt.create_stream(77).await.expect("create stream");
    let unreachable: SocketAddr = "127.0.0.1:1".parse().unwrap();
    stream
        .connect(&socket, 99, unreachable)
        .await
        .expect("connect");

    let mut stream = stream.into_async_stream();
    let close_rx = stream
        .take_close_receiver()
        .expect("close receiver should be available");
    let io_task = tokio::spawn(async move {
        stream.write_all(b"timeout me").await?;
        stream.flush().await
    });

    // Match native libudx: 1s, then 2s intervals, closing on RTO count 7.
    for seconds in [1, 2, 2, 2, 2, 2] {
        tokio::time::advance(Duration::from_secs(seconds)).await;
        tokio::task::yield_now().await;
        assert!(
            !io_task.is_finished(),
            "stream closed before native libudx RTO count 7"
        );
    }
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::task::yield_now().await;

    let io_result = io_task.await.expect("writer task");
    assert!(io_result.is_err(), "flush should fail after RTO exhaustion");
    assert!(
        close_rx.await.is_ok(),
        "processor exit must resolve the close receiver"
    );
}

/// Connect the same stream twice — second connect should fail because the
/// processor task has already been started and the incoming channel consumed.
#[tokio::test]
async fn double_connect() {
    let _ = tracing_subscriber::fmt::try_init();

    with_timeout(Duration::from_secs(5), async {
        let rt = create_runtime();
        let (socket, _addr) = create_bound_socket(&rt).await;
        let stream = rt.create_stream(1).await.expect("create stream");

        let target: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        stream
            .connect(&socket, 10, target)
            .await
            .expect("first connect should succeed");

        let result = stream.connect(&socket, 20, target).await;
        assert!(result.is_err(), "second connect on same stream should fail");
    })
    .await;
}

#[tokio::test]
async fn failed_second_connect_does_not_redirect_live_stream() {
    let _ = tracing_subscriber::fmt::try_init();

    with_timeout(Duration::from_secs(10), async {
        let rt = create_runtime();
        let (stream_a, mut stream_b, socket_a, _socket_b) = create_connected_pair(&rt).await;

        let bogus: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let result = stream_a.connect(&socket_a, 999, bogus).await;
        assert!(result.is_err(), "second connect must fail");

        stream_a
            .write(b"still on original connection")
            .await
            .expect("original connection should remain usable");
        let received = stream_b.read().await.expect("read").expect("EOF");
        assert_eq!(received, b"still on original connection");
    })
    .await;
}

#[tokio::test]
async fn duplicate_local_id_on_same_socket_is_rejected_and_reusable() {
    let _ = tracing_subscriber::fmt::try_init();

    with_timeout(Duration::from_secs(10), async {
        let rt = create_runtime();
        let (socket, _addr) = create_bound_socket(&rt).await;
        let target: SocketAddr = "127.0.0.1:1".parse().unwrap();

        let stream_a = rt.create_stream(7).await.expect("stream_a");
        stream_a
            .connect(&socket, 10, target)
            .await
            .expect("first registration");

        let stream_b = rt.create_stream(7).await.expect("stream_b");
        assert!(
            stream_b.connect(&socket, 11, target).await.is_err(),
            "duplicate local stream id must not replace the live registration"
        );

        stream_a.destroy().await.expect("destroy first stream");
        stream_b
            .connect(&socket, 11, target)
            .await
            .expect("failed registration must leave stream reusable");
        stream_b.destroy().await.expect("destroy second stream");
    })
    .await;
}

#[tokio::test]
async fn shared_runtime_outlives_owner() {
    let _ = tracing_subscriber::fmt::try_init();

    with_timeout(Duration::from_secs(10), async {
        let handle = {
            let owner = create_runtime();
            owner.handle()
        };
        // owner dropped — shared runtime from handle must still work
        let shared = libudx::UdxRuntime::shared(handle);

        let (stream_a, mut stream_b, _socket_a, _socket_b) = create_connected_pair(&shared).await;

        stream_a.write(b"from shared runtime").await.expect("write");
        let received = stream_b.read().await.expect("read").expect("EOF");
        assert_eq!(received, b"from shared runtime");
    })
    .await;
}
