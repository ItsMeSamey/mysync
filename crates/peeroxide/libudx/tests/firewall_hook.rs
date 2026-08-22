#![deny(clippy::all)]

mod common;

use common::{create_bound_socket, create_runtime, with_timeout};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[tokio::test]
async fn firewall_hook_accepts_first_packet() {
    let _ = tracing_subscriber::fmt::try_init();

    with_timeout(Duration::from_secs(10), async {
        let rt = create_runtime();

        let (socket_a, addr_a) = create_bound_socket(&rt).await;
        let (socket_b, _addr_b) = create_bound_socket(&rt).await;

        let id_a = 10u32;
        let id_b = 20u32;

        let mut stream_a = rt.create_stream(id_a).await.expect("create stream_a");
        stream_a
            .set_firewall_hook(&socket_a, id_b, |_, _, _| true)
            .expect("set_firewall_hook");

        let stream_b = rt.create_stream(id_b).await.expect("create stream_b");
        stream_b
            .connect(&socket_b, id_a, addr_a)
            .await
            .expect("stream_b connect");

        let msg = b"hello from firewall hook test";
        stream_b.write(msg).await.expect("stream_b write");

        let data = stream_a
            .read()
            .await
            .expect("stream_a read")
            .expect("stream_a unexpected EOF");
        assert_eq!(&data[..], msg.as_ref());
    })
    .await;
}

#[tokio::test]
async fn firewall_hook_accepts_pure_ack_as_first_packet() {
    with_timeout(Duration::from_secs(10), async {
        let rt = create_runtime();
        let (socket_a, addr_a) = create_bound_socket(&rt).await;
        let (socket_b, _addr_b) = create_bound_socket(&rt).await;

        let fired = Arc::new(AtomicBool::new(false));
        let fired_in_hook = Arc::clone(&fired);
        let stream_a = rt.create_stream(10).await.expect("create stream_a");
        stream_a
            .set_firewall_hook(&socket_a, 20, move |_, _, _| {
                fired_in_hook.store(true, Ordering::Release);
                true
            })
            .expect("set_firewall_hook");

        // A flagless UDX header is a pure cumulative ACK. C libudx passes it
        // through the firewall even when it is the route's first packet.
        let mut ack = [0u8; 20];
        ack[0] = 0xff;
        ack[1] = 1;
        ack[4..8].copy_from_slice(&10u32.to_le_bytes());
        ack[8..12].copy_from_slice(&4_194_304u32.to_le_bytes());
        socket_b.send_to(&ack, addr_a).expect("send pure ACK");

        while !fired.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await;
}
