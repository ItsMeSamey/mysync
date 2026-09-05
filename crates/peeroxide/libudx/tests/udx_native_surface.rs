#![deny(clippy::all)]

mod common;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use libudx::{IpFamily, UdxRuntime, UdxSocketOptions, is_ip, is_ipv4, is_ipv6, network_interfaces};

#[test]
fn ip_helpers_match_udx_native_shape() {
    assert!(is_ipv4("127.0.0.1"));
    assert!(!is_ipv4("256.0.0.1"));
    assert!(is_ipv6("::1"));
    assert!(is_ipv6("fe80::1%eth0"));
    assert!(!is_ipv6("fe80::1%"));
    assert_eq!(is_ip("127.0.0.1"), 4);
    assert_eq!(is_ip("::1"), 6);
    assert_eq!(is_ip("example.invalid"), 0);

    assert!(UdxRuntime::is_ipv4("10.0.0.1"));
    assert!(UdxRuntime::is_ipv6("2001:db8::1"));
    assert_eq!(UdxRuntime::is_ip("not-an-ip"), 0);
}

#[tokio::test]
async fn lookup_respects_literal_family() {
    let runtime = UdxRuntime::new().expect("runtime");

    let v4 = runtime
        .lookup("127.0.0.1", IpFamily::Ipv4)
        .await
        .expect("ipv4 lookup");
    assert_eq!(v4.host, IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_eq!(v4.family, IpFamily::Ipv4);

    let v6 = runtime.lookup_any("::1").await.expect("ipv6 lookup");
    assert!(v6.host.is_ipv6());
    assert_eq!(v6.family, IpFamily::Ipv6);

    assert!(runtime.lookup("127.0.0.1", IpFamily::Ipv6).await.is_err());
}

#[tokio::test]
async fn network_interface_snapshot_and_watcher_are_bounded() {
    let runtime = UdxRuntime::new().expect("runtime");
    let direct = network_interfaces().expect("interfaces");
    let through_runtime = runtime.network_interfaces().expect("runtime interfaces");
    assert_eq!(direct, through_runtime);
    assert!(direct.windows(2).all(|pair| {
        let left = (
            &pair[0].name,
            pair[0].family.as_u8(),
            pair[0].address.to_string(),
        );
        let right = (
            &pair[1].name,
            pair[1].family.as_u8(),
            pair[1].address.to_string(),
        );
        left <= right
    }));

    let mut watcher = runtime
        .watch_network_interfaces_with_interval(Duration::from_millis(10))
        .expect("watcher");
    assert!(watcher.watching());
    assert_eq!(watcher.interfaces(), direct);
    watcher.unwatch();
    assert!(!watcher.watching());
    watcher.watch();
    assert!(watcher.watching());
    watcher.destroy();
    assert!(!watcher.watching());
}

#[tokio::test]
async fn socket_options_buffers_and_runtime_counters_work() {
    common::with_timeout(common::DEFAULT_TIMEOUT, async {
        let runtime = UdxRuntime::new().expect("runtime");
        let options = UdxSocketOptions {
            ipv6_only: false,
            reuse_address: true,
        };
        let sender = runtime
            .create_socket_with_options(options)
            .await
            .expect("sender socket");
        assert_eq!(sender.options(), options);
        assert!(!sender.bound());
        assert!(sender.idle());
        assert!(!sender.busy());
        assert_eq!(sender.stream_count(), 0);
        assert_eq!(sender.address().expect("unbound address"), None);
        sender
            .bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
            .await
            .expect("sender bind");
        assert!(sender.bound());
        assert!(sender.address().expect("bound address").is_some());

        let receiver = runtime.create_socket().await.expect("receiver socket");
        receiver
            .bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
            .await
            .expect("receiver bind");
        let receiver_addr = receiver.local_addr().await.expect("receiver addr");
        let mut rx = receiver.recv_start_bounded().expect("receiver queue");

        let recv_before = sender.recv_buffer_size().expect("recv buffer");
        let send_before = sender.send_buffer_size().expect("send buffer");
        assert!(recv_before > 0);
        assert!(send_before > 0);
        sender
            .set_recv_buffer_size(recv_before.max(64 * 1024))
            .expect("set recv buffer");
        sender
            .set_send_buffer_size(send_before.max(64 * 1024))
            .expect("set send buffer");
        assert!(sender.recv_buffer_size().expect("recv buffer after") > 0);
        assert!(sender.send_buffer_size().expect("send buffer after") > 0);

        let payload = b"udx-native surface counters";
        assert!(
            sender
                .send(payload, receiver_addr, None)
                .await
                .expect("send")
        );
        let datagram = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("receive timeout")
            .expect("receive queue closed");
        assert_eq!(datagram.data, payload);

        // The send worker and receive loop update counters at the actual UDP I/O boundary.
        let sender_stats = sender.stats();
        let receiver_stats = receiver.stats();
        let runtime_stats = runtime.stats();
        assert_eq!(sender_stats.packets_transmitted, 1);
        assert_eq!(sender_stats.bytes_transmitted, payload.len() as u64);
        assert_eq!(receiver_stats.packets_received, 1);
        assert_eq!(receiver_stats.bytes_received, payload.len() as u64);
        assert_eq!(sender_stats.packets_dropped_by_kernel, None);
        assert_eq!(receiver_stats.packets_dropped_by_kernel, None);
        assert_eq!(runtime_stats.packets_dropped_by_kernel, None);
        assert!(runtime_stats.packets_transmitted >= 1);
        assert!(runtime_stats.packets_received >= 1);
        assert!(runtime_stats.bytes_transmitted >= payload.len() as u64);
        assert!(runtime_stats.bytes_received >= payload.len() as u64);
    })
    .await;
}

#[tokio::test]
async fn ipv6_only_socket_rejects_ipv4_bind() {
    let runtime = UdxRuntime::new().expect("runtime");
    let socket = runtime
        .create_socket_with_options(UdxSocketOptions {
            ipv6_only: true,
            reuse_address: false,
        })
        .await
        .expect("socket");
    let result = socket
        .bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn stream_observability_and_interactive_mode_are_public() {
    let runtime = UdxRuntime::new().expect("runtime");
    let mut stream = runtime.create_stream(42).await.expect("stream");

    let initial = stream.stats();
    assert_eq!(initial.mtu, 1200);
    assert_eq!(initial.rtt, 0);
    assert_eq!(initial.cwnd, 10);
    assert_eq!(initial.inflight, 0);
    assert_eq!(initial.rto_count, 0);
    assert_eq!(initial.retransmits, 0);
    assert_eq!(initial.fast_recoveries, 0);
    assert_eq!(initial.bbr_state, 0);
    assert_eq!(initial.bbr_bandwidth, 0.0);
    assert_eq!(stream.rtt(), initial.rtt);
    assert_eq!(stream.cwnd(), initial.cwnd);
    assert_eq!(stream.inflight(), initial.inflight);

    assert!(stream.interactive());
    stream.set_interactive(false);
    assert!(!stream.interactive());
    stream.set_interactive(true);
    assert!(stream.interactive());

    let async_stream = stream.into_async_stream();
    assert_eq!(async_stream.stats().cwnd, 10);
    let control = async_stream.control();
    assert_eq!(control.stats().cwnd, 10);
    assert_eq!(control.rtt(), 0);
    assert_eq!(control.cwnd(), 10);
    assert_eq!(control.inflight(), 0);
}

#[tokio::test]
async fn stream_transport_counters_include_udx_datagrams() {
    common::with_timeout(common::DEFAULT_TIMEOUT, async {
        let runtime = UdxRuntime::new().expect("runtime");
        let (stream_a, mut stream_b, socket_a, socket_b) =
            common::create_connected_pair(&runtime).await;
        let payload = b"transport counters";
        assert!(socket_a.busy());
        assert!(socket_b.busy());
        assert!(socket_a.stream_count() >= 1);
        assert!(socket_b.stream_count() >= 1);

        stream_a.write(payload).await.expect("write");
        stream_a.flush().await.expect("flush");
        let received = stream_b
            .read()
            .await
            .expect("read")
            .expect("stream payload");
        assert_eq!(received, payload);

        let sent = stream_a.stats();
        let received = stream_b.stats();
        assert_eq!(sent.raw_bytes_written, payload.len() as u64);
        assert_eq!(received.raw_bytes_read, payload.len() as u64);
        assert!(sent.packets_transmitted >= 1);
        assert!(received.packets_received >= 1);
        assert!(sent.bytes_transmitted >= payload.len() as u64 + 20);
        assert!(received.bytes_received >= payload.len() as u64 + 20);
        assert!(sent.bytes_transmitted > sent.raw_bytes_written);
        assert!(received.bytes_received > received.raw_bytes_read);

        assert!(socket_a.stats().bytes_transmitted >= sent.bytes_transmitted);
        assert!(socket_b.stats().bytes_received >= received.bytes_received);
    })
    .await;
}
