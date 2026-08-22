#![deny(clippy::all)]
#![allow(deprecated)] // Intentionally exercises the legacy recv_start API.

mod common;

use std::net::SocketAddr;
use std::time::Duration;

use common::{DEFAULT_TIMEOUT, create_bound_socket, create_runtime, with_timeout};

#[tokio::test]
async fn socket_bind_and_local_addr() {
    let _ = tracing_subscriber::fmt::try_init();

    with_timeout(DEFAULT_TIMEOUT, async {
        let runtime = create_runtime();
        let (socket, addr) = create_bound_socket(&runtime).await;

        assert!(
            addr.port() > 0,
            "expected non-zero port, got {}",
            addr.port()
        );
        assert_eq!(addr.ip(), "127.0.0.1".parse::<std::net::IpAddr>().unwrap());

        socket.close().await.expect("close failed");
    })
    .await;
}

#[tokio::test]
async fn socket_send_recv_datagram() {
    let _ = tracing_subscriber::fmt::try_init();

    with_timeout(DEFAULT_TIMEOUT, async {
        let runtime = create_runtime();
        let (socket_a, addr_a) = create_bound_socket(&runtime).await;
        let (socket_b, addr_b) = create_bound_socket(&runtime).await;

        let mut rx = socket_b.recv_start().expect("recv_start failed");

        let test_data = b"hello datagram";
        socket_a.send_to(test_data, addr_b).expect("send_to failed");

        let datagram = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("recv timed out")
            .expect("channel closed");

        assert_eq!(datagram.data, test_data);
        assert_eq!(datagram.addr.port(), addr_a.port());

        socket_a.close().await.expect("close a failed");
        socket_b.close().await.expect("close b failed");
    })
    .await;
}

#[tokio::test]
async fn recv_start_broadcasts_to_multiple_receivers() {
    let runtime = create_runtime();
    let (socket_a, _addr_a) = create_bound_socket(&runtime).await;
    let (socket_b, addr_b) = create_bound_socket(&runtime).await;

    let mut first = socket_b.recv_start().expect("first recv_start");
    let mut second = socket_b.recv_start().expect("second recv_start");

    socket_a.send_to(b"broadcast", addr_b).expect("send_to");

    let first_msg = tokio::time::timeout(Duration::from_secs(2), first.recv())
        .await
        .expect("first receiver timed out")
        .expect("first receiver closed");
    let second_msg = tokio::time::timeout(Duration::from_secs(2), second.recv())
        .await
        .expect("second receiver timed out")
        .expect("second receiver closed");

    assert_eq!(first_msg.data, b"broadcast");
    assert_eq!(second_msg.data, b"broadcast");
}

#[tokio::test]
async fn per_datagram_ttl_is_restored_after_send() {
    let runtime = create_runtime();
    let (socket_a, _addr_a) = create_bound_socket(&runtime).await;
    let (socket_b, addr_b) = create_bound_socket(&runtime).await;
    let mut rx = socket_b.recv_start().expect("recv_start");

    socket_a.set_ttl(37).expect("set baseline ttl");
    socket_a
        .send_to_with_ttl(b"ttl", addr_b, 5)
        .expect("send with ttl");

    let datagram = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("receiver timed out")
        .expect("receiver closed");
    assert_eq!(datagram.data, b"ttl");
    assert_eq!(socket_a.ttl().expect("read ttl"), 37);
}

#[tokio::test]
async fn socket_close() {
    let _ = tracing_subscriber::fmt::try_init();

    with_timeout(DEFAULT_TIMEOUT, async {
        let runtime = create_runtime();
        let socket = runtime.create_socket().await.expect("create socket failed");
        socket
            .bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
            .await
            .expect("bind failed");

        socket.close().await.expect("close failed");
    })
    .await;
}

#[tokio::test]
async fn socket_close_invalidates_clones_and_releases_port() {
    with_timeout(DEFAULT_TIMEOUT, async {
        let runtime = create_runtime();
        let socket = runtime.create_socket().await.expect("create socket");
        socket
            .bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
            .await
            .expect("bind");
        let addr = socket.local_addr().await.expect("local addr");
        let clone = socket.clone();

        socket.close().await.expect("close");
        assert!(clone.local_addr().await.is_err());

        let rebound = runtime.create_socket().await.expect("create rebound");
        rebound.bind(addr).await.expect("port released after close");
    })
    .await;
}
