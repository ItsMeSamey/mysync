#![deny(clippy::all)]

mod common;

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};

struct VecWriter(Vec<u8>);

impl AsyncWrite for VecWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().0.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn async_stream_read_write_basic() {
    let _ = tracing_subscriber::fmt::try_init();
    common::with_timeout(common::DEFAULT_TIMEOUT, async {
        let runtime = common::create_runtime();
        let (stream_a, stream_b, _socket_a, _socket_b) =
            common::create_connected_pair(&runtime).await;
        let mut async_a = stream_a.into_async_stream();
        let mut async_b = stream_b.into_async_stream();

        let payload = common::random_payload(100);
        let payload_clone = payload.clone();

        let write_task = tokio::spawn(async move {
            async_a
                .write_all(&payload_clone)
                .await
                .expect("write_all failed");
        });
        let read_task = tokio::spawn(async move {
            let mut buf = vec![0u8; 100];
            async_b
                .read_exact(&mut buf)
                .await
                .expect("read_exact failed");
            buf
        });

        write_task.await.expect("write task panicked");
        let received = read_task.await.expect("read task panicked");
        common::verify_payload(&payload, &received);
    })
    .await;
}

#[tokio::test]
async fn framed_stream_coalesces_one_length_prefixed_record() {
    common::with_timeout(common::DEFAULT_TIMEOUT, async {
        let runtime = common::create_runtime();
        let (stream_a, mut stream_b, _socket_a, _socket_b) =
            common::create_connected_pair(&runtime).await;
        stream_b.set_framed(true);
        let stream_b = stream_b.into_async_stream();

        // udx-native's framed mode reads the 24-bit little-endian payload
        // length from bytes 0..3 and waits for exactly 3 + len bytes.
        let frame = b"\x05\x00\x00hello";
        let writer = tokio::spawn(async move {
            stream_a
                .write(&frame[..4])
                .await
                .expect("first frame fragment");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            stream_a
                .write(&frame[4..])
                .await
                .expect("second frame fragment");
        });

        let reader = tokio::spawn(async move {
            let mut stream_b = stream_b;
            let mut buf = [0u8; 64];
            let n = stream_b.read(&mut buf).await.expect("framed read");
            (n, buf)
        });

        writer.await.expect("writer task");
        let (n, buf) = reader.await.expect("reader task");
        assert_eq!(n, frame.len());
        assert_eq!(&buf[..n], frame);
    })
    .await;
}

#[tokio::test]
async fn async_stream_can_migrate_live_to_new_socket_pair() {
    common::with_timeout(common::DEFAULT_TIMEOUT, async {
        let runtime = common::create_runtime();
        let (stream_a, stream_b, _old_socket_a, _old_socket_b) =
            common::create_connected_pair(&runtime).await;
        let mut async_a = stream_a.into_async_stream();
        let mut async_b = stream_b.into_async_stream();
        let control_a = async_a.control();
        let control_b = async_b.control();

        let mut before = [0u8; 6];
        let (write_before, read_before) = tokio::join!(
            async_a.write_all(b"before"),
            async_b.read_exact(&mut before)
        );
        write_before.expect("pre-migration write");
        read_before.expect("pre-migration read");
        assert_eq!(&before, b"before");

        let (new_socket_a, new_addr_a) = common::create_bound_socket(&runtime).await;
        let (new_socket_b, new_addr_b) = common::create_bound_socket(&runtime).await;
        control_a
            .change_remote(&new_socket_a, 2, new_addr_b)
            .expect("migrate A route");
        control_b
            .change_remote(&new_socket_b, 1, new_addr_a)
            .expect("migrate B route");

        let (confirm_a, confirm_b) =
            tokio::join!(control_a.confirm_remote(), control_b.confirm_remote());
        confirm_a.expect("confirm A migrated route");
        confirm_b.expect("confirm B migrated route");

        // The active stream registration must keep migrated sockets alive.
        // Higher layers perform migration from background tasks and cannot
        // rely on the temporary socket handles surviving afterwards.
        drop(new_socket_a);
        drop(new_socket_b);

        let mut after_a = [0u8; 7];
        let (write_a, read_a) = tokio::join!(
            async_a.write_all(b"after-a"),
            async_b.read_exact(&mut after_a)
        );
        write_a.expect("post-migration A write");
        read_a.expect("post-migration B read");
        assert_eq!(&after_a, b"after-a");

        let mut after_b = [0u8; 7];
        let (write_b, read_b) = tokio::join!(
            async_b.write_all(b"after-b"),
            async_a.read_exact(&mut after_b)
        );
        write_b.expect("post-migration B write");
        read_b.expect("post-migration A read");
        assert_eq!(&after_b, b"after-b");
    })
    .await;
}

#[tokio::test]
async fn stale_handoff_token_cannot_evict_new_stream_owner() {
    common::with_timeout(common::DEFAULT_TIMEOUT, async {
        let runtime = common::create_runtime();
        let (stream_a, _stream_b, _socket_a, _socket_b) =
            common::create_connected_pair(&runtime).await;
        let async_a = stream_a.into_async_stream();
        let control_a = async_a.control();

        let (candidate_socket, candidate_addr) = common::create_bound_socket(&runtime).await;
        let temp = runtime.create_stream(1).await.expect("temporary stream");
        temp.set_firewall_hook(&candidate_socket, 2, |_socket, _port, _ip| true)
            .expect("register temporary listener");
        let stale = temp.handoff_token().expect("handoff token");
        temp.destroy().await.expect("destroy temporary listener");

        let replacement = runtime.create_stream(1).await.expect("replacement stream");
        replacement
            .set_firewall_hook(&candidate_socket, 2, |_socket, _port, _ip| true)
            .expect("register replacement listener");

        let err = match control_a.begin_remote_change_with_handoff(stale, 2, candidate_addr) {
            Ok(_) => panic!("stale token must not evict replacement owner"),
            Err(err) => err,
        };
        assert!(matches!(err, libudx::UdxError::Io(_)));

        // The replacement listener must still own the slot after the rejected
        // handoff, so a third stream with the same id cannot register there.
        let third = runtime.create_stream(1).await.expect("third stream");
        assert!(
            third
                .set_firewall_hook(&candidate_socket, 2, |_socket, _port, _ip| true)
                .is_err()
        );
    })
    .await;
}

#[tokio::test]
async fn immediate_route_change_retires_only_the_superseded_candidate() {
    common::with_timeout(common::DEFAULT_TIMEOUT, async {
        let runtime = common::create_runtime();
        let (stream_a, stream_b, _old_a, _old_b) = common::create_connected_pair(&runtime).await;
        let mut a = stream_a.into_async_stream();
        let mut b = stream_b.into_async_stream();
        let control = a.control();
        let (abandoned, abandoned_addr) = common::create_bound_socket(&runtime).await;
        let listener = runtime.create_stream(1).await.unwrap();
        listener
            .set_firewall_hook(&abandoned, 2, |_, _, _| true)
            .unwrap();
        let stale = control
            .begin_remote_change_with_handoff(listener.handoff_token().unwrap(), 2, abandoned_addr)
            .unwrap();
        let (replacement, addr_a) = common::create_bound_socket(&runtime).await;
        let (remote, addr_b) = common::create_bound_socket(&runtime).await;
        control.change_remote(&replacement, 2, addr_b).unwrap();
        b.control().change_remote(&remote, 1, addr_a).unwrap();
        let selected = control.route_snapshot().unwrap();
        assert!(stale.commit_observed().is_err());
        assert!(selected.same_route(&control.route_snapshot().unwrap()));
        assert!(control.socket_for_route(&selected).is_some());

        // A fresh token from the original temporary listener can reclaim the demux slot.
        let candidate = control
            .begin_remote_change_with_handoff(listener.handoff_token().unwrap(), 2, abandoned_addr)
            .unwrap();
        control.change_remote(&replacement, 2, addr_b).unwrap();
        let current = control
            .begin_remote_change(&replacement, 2, addr_b)
            .unwrap();
        assert!(candidate.commit_observed().is_err());
        let current_route = current.commit_observed().unwrap().unwrap();
        assert!(control.socket_for_route(&current_route).is_some());
        let mut received = [0; 4];
        let (sent, read) = tokio::join!(a.write_all(b"kept"), b.read_exact(&mut received));
        sent.unwrap();
        read.unwrap();
        assert_eq!(&received, b"kept");
    })
    .await;
}

#[tokio::test]
async fn repeated_staging_keeps_active_ordered_bytes_and_acks_flowing() {
    common::with_timeout(common::DEFAULT_TIMEOUT, async {
        let runtime = common::create_runtime();
        let (a, b, socket_a, socket_b) = common::create_connected_pair(&runtime).await;
        let mut a = a.into_async_stream();
        let mut b = b.into_async_stream();
        let sender = a.control();
        let peer = b.control();
        let active = sender.route_snapshot().unwrap();
        let (unused, addr) = common::create_bound_socket(&runtime).await;
        sender
            .begin_remote_change(&unused, 2, addr)
            .unwrap()
            .rollback();
        let mut candidate = sender
            .begin_remote_change(&socket_a, 2, active.remote_addr())
            .unwrap();

        let payload = common::random_payload(32 * 1024);
        sender.write_ordered(&payload).await.unwrap();
        peer.write_ordered(b"return").await.unwrap();
        let mut received = vec![0; payload.len()];
        let mut reply = [0; 6];
        let (read, returned, ack, peer_ack) = tokio::join!(
            b.read_exact(&mut received),
            a.read_exact(&mut reply),
            sender.confirm_remote(),
            peer.confirm_remote(),
        );
        read.unwrap();
        returned.unwrap();
        ack.unwrap();
        peer_ack.unwrap();
        assert_eq!(received, payload);
        assert_eq!(&reply, b"return");
        peer.send_message(b"ordinary message").await.unwrap();
        assert_eq!(
            a.recv_message().await.unwrap().unwrap(),
            b"ordinary message"
        );
        {
            let confirmed = candidate.confirmed();
            tokio::pin!(confirmed);
            tokio::select! {
                biased;
                _ = &mut confirmed => panic!("ordinary active message confirmed the candidate"),
                _ = std::future::ready(()) => {}
            }
            let remote = peer.route_snapshot().unwrap().remote_addr();
            let peer_candidate = peer.begin_remote_change(&socket_b, 1, remote).unwrap();
            peer_candidate.probe().await.unwrap();
            confirmed.await.unwrap();
            peer_candidate.rollback();
        }
        candidate.rollback();
        assert!(active.same_route(&sender.route_snapshot().unwrap()));
    })
    .await;
}

#[tokio::test]
async fn staged_route_change_rolls_back_without_disrupting_active_route() {
    common::with_timeout(common::DEFAULT_TIMEOUT, async {
        let runtime = common::create_runtime();
        let (stream_a, stream_b, _socket_a, _socket_b) =
            common::create_connected_pair(&runtime).await;
        let mut async_a = stream_a.into_async_stream();
        let mut async_b = stream_b.into_async_stream();
        let control_a = async_a.control();

        let (candidate_socket, _candidate_addr) = common::create_bound_socket(&runtime).await;
        let blackhole: std::net::SocketAddr = "127.0.0.1:9".parse().unwrap();
        let candidate = control_a
            .begin_remote_change(&candidate_socket, 2, blackhole)
            .expect("stage candidate");
        candidate.probe().await.expect("candidate probe");
        drop(candidate);

        let mut received = [0u8; 8];
        let (write, read) = tokio::join!(
            async_a.write_all(b"fallback"),
            async_b.read_exact(&mut received)
        );
        write.expect("active route write after rollback");
        read.expect("active route read after rollback");
        assert_eq!(&received, b"fallback");
    })
    .await;
}

#[tokio::test]
async fn staged_route_change_commits_only_after_candidate_messages_cross() {
    common::with_timeout(common::DEFAULT_TIMEOUT, async {
        let runtime = common::create_runtime();
        let (stream_a, stream_b, _old_socket_a, _old_socket_b) =
            common::create_connected_pair(&runtime).await;
        let mut async_a = stream_a.into_async_stream();
        let mut async_b = stream_b.into_async_stream();
        let control_a = async_a.control();
        let control_b = async_b.control();

        let (new_socket_a, new_addr_a) = common::create_bound_socket(&runtime).await;
        let (new_socket_b, new_addr_b) = common::create_bound_socket(&runtime).await;
        let mut change_a = control_a
            .begin_remote_change(&new_socket_a, 2, new_addr_b)
            .expect("stage A");
        let mut change_b = control_b
            .begin_remote_change(&new_socket_b, 1, new_addr_a)
            .expect("stage B");

        let (probe_a, probe_b) = tokio::join!(change_a.probe(), change_b.probe());
        probe_a.expect("probe A");
        probe_b.expect("probe B");
        let (confirmed_a, confirmed_b) = tokio::join!(change_a.confirmed(), change_b.confirmed());
        confirmed_a.expect("candidate A observed");
        confirmed_b.expect("candidate B observed");
        change_a.commit().expect("commit A");
        change_b.commit().expect("commit B");

        drop(new_socket_a);
        drop(new_socket_b);

        let mut received = [0u8; 6];
        let (write, read) = tokio::join!(
            async_a.write_all(b"direct"),
            async_b.read_exact(&mut received)
        );
        write.expect("direct write");
        read.expect("direct read");
        assert_eq!(&received, b"direct");
    })
    .await;
}

#[tokio::test]
async fn unordered_message_lane_does_not_advance_reliable_stream() {
    common::with_timeout(common::DEFAULT_TIMEOUT, async {
        let runtime = common::create_runtime();
        let (stream_a, stream_b, _socket_a, _socket_b) =
            common::create_connected_pair(&runtime).await;
        let mut async_a = stream_a.into_async_stream();
        let mut async_b = stream_b.into_async_stream();
        let control_a = async_a.control();

        control_a
            .send_message(b"unordered")
            .await
            .expect("send UDX MESSAGE");
        let message = async_b
            .recv_message()
            .await
            .expect("receive UDX MESSAGE")
            .expect("message channel open");
        assert_eq!(message, b"unordered");

        let mut reliable = [0u8; 8];
        let (write, read) = tokio::join!(
            async_a.write_all(b"reliable"),
            async_b.read_exact(&mut reliable)
        );
        write.expect("reliable write after MESSAGE");
        read.expect("reliable read after MESSAGE");
        assert_eq!(&reliable, b"reliable");
    })
    .await;
}

#[tokio::test]
async fn async_stream_partial_read() {
    let _ = tracing_subscriber::fmt::try_init();
    common::with_timeout(common::DEFAULT_TIMEOUT, async {
        let runtime = common::create_runtime();
        let (stream_a, stream_b, _socket_a, _socket_b) =
            common::create_connected_pair(&runtime).await;
        let mut async_a = stream_a.into_async_stream();
        let mut async_b = stream_b.into_async_stream();

        let payload = common::random_payload(1000);
        let payload_clone = payload.clone();

        let write_task = tokio::spawn(async move {
            async_a
                .write_all(&payload_clone)
                .await
                .expect("write_all 1000 bytes failed");
            async_a
                .shutdown()
                .await
                .expect("shutdown after partial write failed");
        });
        let read_task = tokio::spawn(async move {
            let mut received = Vec::new();
            let mut buf = [0u8; 100];
            loop {
                let n = async_b.read(&mut buf).await.expect("read chunk failed");
                if n == 0 {
                    break;
                }
                received.extend_from_slice(&buf[..n]);
            }
            received
        });

        write_task.await.expect("write task panicked");
        let received = read_task.await.expect("read task panicked");
        common::verify_payload(&payload, &received);
    })
    .await;
}

#[tokio::test]
async fn async_stream_flush() {
    let _ = tracing_subscriber::fmt::try_init();
    common::with_timeout(common::DEFAULT_TIMEOUT, async {
        let runtime = common::create_runtime();
        let (stream_a, stream_b, _socket_a, _socket_b) =
            common::create_connected_pair(&runtime).await;
        let mut async_a = stream_a.into_async_stream();
        let mut async_b = stream_b.into_async_stream();

        let payload = common::random_payload(32);

        let write_task = tokio::spawn(async move {
            async_a
                .write_all(&payload)
                .await
                .expect("write_all before flush failed");
            async_a.flush().await.expect("flush failed");
        });
        let mut buf = [0u8; 32];
        async_b
            .read_exact(&mut buf)
            .await
            .expect("read_exact in flush test failed");
        write_task.await.expect("write task panicked");
    })
    .await;
}

#[tokio::test]
async fn async_stream_shutdown() {
    let _ = tracing_subscriber::fmt::try_init();
    common::with_timeout(common::DEFAULT_TIMEOUT, async {
        let runtime = common::create_runtime();
        let (stream_a, stream_b, _socket_a, _socket_b) =
            common::create_connected_pair(&runtime).await;
        let mut async_a = stream_a.into_async_stream();
        let mut async_b = stream_b.into_async_stream();

        let shutdown_task = tokio::spawn(async move {
            async_a.shutdown().await.expect("shutdown failed");
        });
        let mut buf = [0u8; 64];
        let n = async_b
            .read(&mut buf)
            .await
            .expect("read after shutdown failed");
        assert_eq!(n, 0, "expected EOF (0 bytes), got {n}");
        shutdown_task.await.expect("shutdown task panicked");
    })
    .await;
}

#[tokio::test]
async fn dropping_async_stream_notifies_remote() {
    let _ = tracing_subscriber::fmt::try_init();
    common::with_timeout(common::DEFAULT_TIMEOUT, async {
        let runtime = common::create_runtime();
        let (stream_a, stream_b, _socket_a, _socket_b) =
            common::create_connected_pair(&runtime).await;
        let async_a = stream_a.into_async_stream();
        let mut async_b = stream_b.into_async_stream();

        drop(async_a);

        let mut buf = [0u8; 1];
        let n = async_b
            .read(&mut buf)
            .await
            .expect("read after remote drop failed");
        assert_eq!(n, 0, "expected EOF after remote async stream was dropped");
    })
    .await;
}

#[tokio::test]
async fn async_stream_eof() {
    let _ = tracing_subscriber::fmt::try_init();
    common::with_timeout(common::DEFAULT_TIMEOUT, async {
        let runtime = common::create_runtime();
        let (stream_a, stream_b, _socket_a, _socket_b) =
            common::create_connected_pair(&runtime).await;
        let mut async_a = stream_a.into_async_stream();
        let mut async_b = stream_b.into_async_stream();

        let payload = common::random_payload(64);
        let payload_clone = payload.clone();

        let write_task = tokio::spawn(async move {
            async_a
                .write_all(&payload_clone)
                .await
                .expect("write_all for eof test failed");
            async_a
                .shutdown()
                .await
                .expect("shutdown for eof test failed");
        });

        let mut received = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            let n = async_b
                .read(&mut buf)
                .await
                .expect("read in eof loop failed");
            if n == 0 {
                break;
            }
            received.extend_from_slice(&buf[..n]);
        }

        write_task.await.expect("write task panicked");
        common::verify_payload(&payload, &received);
    })
    .await;
}

#[tokio::test]
async fn async_stream_tokio_copy() {
    let _ = tracing_subscriber::fmt::try_init();
    common::with_timeout(common::DEFAULT_TIMEOUT, async {
        let runtime = common::create_runtime();
        let (stream_a, stream_b, _socket_a, _socket_b) =
            common::create_connected_pair(&runtime).await;
        let mut async_a = stream_a.into_async_stream();
        let mut async_b = stream_b.into_async_stream();

        let payload = common::random_payload(1024 * 1024);
        let payload_clone = payload.clone();

        let write_task = tokio::spawn(async move {
            async_a
                .write_all(&payload_clone)
                .await
                .expect("write_all 1MB failed");
            async_a
                .shutdown()
                .await
                .expect("shutdown after 1MB write failed");
        });

        let mut sink = VecWriter(Vec::new());
        tokio::io::copy(&mut async_b, &mut sink)
            .await
            .expect("tokio::io::copy failed");
        let received = sink.0;

        write_task.await.expect("write task panicked");
        common::verify_payload(&payload, &received);
    })
    .await;
}
