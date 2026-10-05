mod common;

#[path = "../../tests/node_runtime.rs"]
mod node_runtime;
use node_runtime::node_runtime;

use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::process::{Command, Stdio};
use std::time::Duration;

use common::{create_connected_pair, create_runtime, node_script_path, with_timeout};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::test]
async fn combined_data_and_message_flags_deliver_both_lanes() {
    with_timeout(Duration::from_secs(10), async {
        let runtime = create_runtime();
        let (mut stream_a, _stream_b, socket_a, socket_b) = create_connected_pair(&runtime).await;
        let addr_a = socket_a.local_addr().await.expect("socket A address");

        let payload = b"combined";
        let mut packet = vec![0u8; 20 + payload.len()];
        packet[0] = 0xff;
        packet[1] = 1;
        packet[2] = 0x01 | 0x08; // DATA | MESSAGE
        packet[4..8].copy_from_slice(&1u32.to_le_bytes());
        packet[8..12].copy_from_slice(&4_194_304u32.to_le_bytes());
        packet[20..].copy_from_slice(payload);
        socket_b
            .send_to(&packet, addr_a)
            .expect("send combined frame");

        assert_eq!(
            stream_a.read().await.expect("read").expect("data event"),
            payload
        );
        assert_eq!(
            stream_a
                .recv_message()
                .await
                .expect("message read")
                .expect("message event"),
            payload
        );
    })
    .await;
}

#[tokio::test]
async fn stream_message_larger_than_four_kib_matches_udx_native() {
    with_timeout(Duration::from_secs(10), async {
        let runtime = create_runtime();
        let (mut stream_a, stream_b, _socket_a, _socket_b) = create_connected_pair(&runtime).await;
        let payload = vec![0x5a; 8192];

        stream_b
            .send_message(&payload)
            .await
            .expect("send large message");
        assert_eq!(
            stream_a
                .recv_message()
                .await
                .expect("message read")
                .expect("message event"),
            payload
        );
    })
    .await;
}

#[tokio::test]
async fn udx_message_interop_with_node() {
    with_timeout(Duration::from_secs(20), async {
        run_message_interop()
            .await
            .expect("UDX MESSAGE interop failed");
    })
    .await;
}

async fn run_message_interop() -> Result<(), Box<dyn std::error::Error>> {
    let mut child = Command::new(node_runtime())
        .arg(node_script_path("udx-message.js"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;

    let stdout = child.stdout.take().expect("node stdout");
    let mut stdin = child.stdin.take().expect("node stdin");
    // std::process::ChildStdout is blocking. Reading it directly inside this
    // current-thread Tokio test can deadlock the UDX processor task: if the
    // Node MESSAGE event arrives before its DATA event, read_line() blocks the
    // only runtime thread while the reliable DATA send is still queued. Keep
    // blocking child I/O on a dedicated reader thread instead.
    let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let reader_thread = std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if line_tx.send(line).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let mut line = line_rx.recv().await.ok_or("node stdout closed")?;
    let info: serde_json::Value = serde_json::from_str(line.trim())?;
    let node_port = info["port"].as_u64().expect("node port") as u16;
    let node_local_id = info["localId"].as_u64().expect("node local id") as u32;
    let rust_local_id = info["remoteId"].as_u64().expect("rust local id") as u32;

    let runtime = create_runtime();
    let socket = runtime.create_socket().await?;
    socket.bind("127.0.0.1:0".parse::<SocketAddr>()?).await?;
    let rust_port = socket.local_addr().await?.port();

    writeln!(stdin, "{}", serde_json::json!({ "port": rust_port }))?;
    stdin.flush()?;

    let mut stream = runtime.create_stream(rust_local_id).await?;
    stream
        .connect(
            &socket,
            node_local_id,
            format!("127.0.0.1:{node_port}").parse()?,
        )
        .await?;

    line = line_rx.recv().await.ok_or("node stdout closed")?;
    let ready: serde_json::Value = serde_json::from_str(line.trim())?;
    assert_eq!(ready["ready"].as_bool(), Some(true));

    stream.send_message(b"rust-message").await?;
    stream.write(b"rust-ordered").await?;

    let node_message = stream.recv_message().await?.expect("Node MESSAGE payload");
    assert_eq!(node_message, b"node-message");
    let node_ordered = stream.read().await?.expect("Node ordered payload");
    assert_eq!(node_ordered, b"node-ordered");

    let expected_message = hex(b"rust-message");
    let expected_ordered = hex(b"rust-ordered");
    let mut saw_message = false;
    let mut saw_ordered = false;
    for _ in 0..2 {
        line = line_rx.recv().await.ok_or("node stdout closed")?;
        let event: serde_json::Value = serde_json::from_str(line.trim())?;
        match event["event"].as_str() {
            Some("message") => {
                assert_eq!(event["payload"].as_str(), Some(expected_message.as_str()));
                saw_message = true;
            }
            Some("data") => {
                assert_eq!(event["payload"].as_str(), Some(expected_ordered.as_str()));
                saw_ordered = true;
            }
            other => panic!("unexpected Node event: {other:?}: {event}"),
        }
    }
    assert!(saw_message && saw_ordered);

    stream.destroy().await?;
    socket.close().await?;
    drop(runtime);
    let status = child.wait()?;
    reader_thread.join().expect("node stdout reader thread");
    assert!(status.success(), "Node process exited with {status}");
    Ok(())
}
