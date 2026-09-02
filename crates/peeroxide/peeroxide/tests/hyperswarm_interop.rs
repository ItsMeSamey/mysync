//! M8 interop: Rust peeroxide (Hyperswarm) ↔ Node.js hyperswarm.
//!
//! 1. Node.js creates a local testnet + Hyperswarm, joins a topic as server.
//! 2. Rust peeroxide joins the same topic as client, discovers the peer,
//!    and receives a SwarmConnection through the channel.

use std::io::{BufRead, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use peeroxide::{JoinOpts, SwarmConfig, discovery_key, spawn};
use peeroxide_dht::hyperdht::HyperDhtConfig;
use peeroxide_dht::rpc::DhtConfig;
use serde_json::Value;

fn server_script_path() -> String {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set");
    format!("{manifest}/../tests/node/hyperswarm-server.js")
}

struct JsSwarm {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    lines: Arc<Mutex<Vec<String>>>,
    _reader_thread: std::thread::JoinHandle<()>,
    next_id: u32,
}

impl JsSwarm {
    fn start() -> Self {
        let mut child = Command::new("node")
            .arg(server_script_path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("failed to spawn node hyperswarm-server.js");

        let stdout = child.stdout.take().expect("no stdout");
        let stdin = child.stdin.take().expect("no stdin");
        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let lines_clone = lines.clone();

        let reader_thread = std::thread::spawn(move || {
            let reader = std::io::BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                lines_clone.lock().unwrap().push(line);
            }
        });

        Self {
            child,
            stdin,
            lines,
            _reader_thread: reader_thread,
            next_id: 1,
        }
    }

    fn read_ready(&self) -> (u16, String) {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            {
                let lines = self.lines.lock().unwrap();
                if let Some(line) = lines.first() {
                    let v: Value = serde_json::from_str(line).expect("invalid JSON from JS");
                    assert!(v["ready"].as_bool().unwrap_or(false), "JS not ready");
                    let port = v["port"].as_u64().expect("missing port") as u16;
                    let pk = v["publicKey"]
                        .as_str()
                        .expect("missing publicKey")
                        .to_string();
                    return (port, pk);
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for JS ready"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn send_cmd(&mut self, cmd: Value) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = cmd;
        msg["id"] = serde_json::json!(id);
        let line = serde_json::to_string(&msg).unwrap() + "\n";
        self.stdin
            .write_all(line.as_bytes())
            .expect("write to JS stdin");
        self.stdin.flush().expect("flush JS stdin");
        id
    }

    fn wait_reply(&self, id: u32) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            {
                let lines = self.lines.lock().unwrap();
                for line in lines.iter() {
                    if let Ok(v) = serde_json::from_str::<Value>(line) {
                        if v["id"].as_u64() == Some(id as u64) {
                            return v;
                        }
                    }
                }
            }
            if std::time::Instant::now() >= deadline {
                let snapshot = self.lines.lock().unwrap().clone();
                panic!("timed out waiting for JS reply id={id}; lines={snapshot:?}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_event(&self, event_name: &str) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            {
                let lines = self.lines.lock().unwrap();
                for line in lines.iter() {
                    if let Ok(v) = serde_json::from_str::<Value>(line) {
                        if v["event"].as_str() == Some(event_name) {
                            return v;
                        }
                    }
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for JS event '{event_name}'"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_event_payload(&self, event_name: &str, payload_hex: &str) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            {
                let lines = self.lines.lock().unwrap();
                for line in lines.iter() {
                    if let Ok(v) = serde_json::from_str::<Value>(line) {
                        if v["event"].as_str() == Some(event_name)
                            && v["payload"].as_str() == Some(payload_hex)
                        {
                            return v;
                        }
                    }
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for JS event '{event_name}' with payload {payload_hex}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn join_server(&mut self, topic_hex: &str) {
        let id = self.send_cmd(serde_json::json!({ "cmd": "join", "topic": topic_hex }));
        let reply = self.wait_reply(id);
        assert!(
            reply["ok"].as_bool().unwrap_or(false),
            "JS join failed: {reply}"
        );
    }

    fn join_client(&mut self, topic_hex: &str) {
        let id = self.send_cmd(serde_json::json!({ "cmd": "join_client", "topic": topic_hex }));
        let reply = self.wait_reply(id);
        assert!(
            reply["ok"].as_bool().unwrap_or(false),
            "JS client join failed: {reply}"
        );
    }

    fn close_connections(&mut self) {
        let id = self.send_cmd(serde_json::json!({ "cmd": "close_connections" }));
        let reply = self.wait_reply(id);
        assert!(
            reply["ok"].as_bool().unwrap_or(false),
            "JS close_connections failed: {reply}"
        );
    }

    fn listen(&mut self) {
        let id = self.send_cmd(serde_json::json!({ "cmd": "listen" }));
        let reply = self.wait_reply(id);
        assert!(
            reply["ok"].as_bool().unwrap_or(false),
            "JS listen failed: {reply}"
        );
    }

    fn join_peer(&mut self, public_key_hex: &str) {
        let id = self.send_cmd(serde_json::json!({
            "cmd": "join_peer",
            "publicKey": public_key_hex,
        }));
        let reply = self.wait_reply(id);
        assert!(
            reply["ok"].as_bool().unwrap_or(false),
            "JS joinPeer failed: {reply}"
        );
    }

    fn find_peer(&mut self, public_key_hex: &str) -> Value {
        let id = self.send_cmd(serde_json::json!({
            "cmd": "find_peer",
            "publicKey": public_key_hex,
        }));
        self.wait_reply(id)
    }

    fn send_unordered(&mut self, payload: &[u8]) {
        let id = self.send_cmd(serde_json::json!({
            "cmd": "send_unordered",
            "payload": hex::encode(payload),
        }));
        let reply = self.wait_reply(id);
        assert!(
            reply["ok"].as_bool().unwrap_or(false),
            "JS unordered send failed: {reply}"
        );
    }

    fn try_send_unordered(&mut self, payload: &[u8]) {
        let id = self.send_cmd(serde_json::json!({
            "cmd": "try_send_unordered",
            "payload": hex::encode(payload),
        }));
        let reply = self.wait_reply(id);
        assert!(
            reply["ok"].as_bool().unwrap_or(false),
            "JS unordered trySend failed: {reply}"
        );
    }
}

impl Drop for JsSwarm {
    fn drop(&mut self) {
        let _ = self.stdin.write_all(b"{\"cmd\":\"shutdown\",\"id\":0}\n");
        let _ = self.stdin.flush();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn rust_config(bs_port: u16) -> SwarmConfig {
    let mut dht_config = DhtConfig::default();
    dht_config.bootstrap = vec![format!("127.0.0.1:{bs_port}")];
    dht_config.port = 0;
    dht_config.host = "127.0.0.1".to_string();
    dht_config.firewalled = true;

    let mut hyper_config = HyperDhtConfig::default();
    hyper_config.dht = dht_config;

    let mut config = SwarmConfig::default();
    config.dht = hyper_config;
    config
}

#[tokio::test]
#[ignore = "requires pinned Node oracle dependencies in crates/peeroxide/tests/node"]
async fn hyperswarm_cross_language_connect() {
    let _ = tracing_subscriber::fmt::try_init();

    let result = tokio::time::timeout(Duration::from_secs(60), run_interop()).await;

    match result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => panic!("hyperswarm interop test failed: {e}"),
        Err(_) => panic!("hyperswarm interop test timed out after 60s"),
    }
}

async fn run_interop() -> Result<(), Box<dyn std::error::Error>> {
    let mut js = JsSwarm::start();
    let (bs_port, _server_pk) = js.read_ready();
    tracing::info!(bs_port, "JS testnet ready");

    let topic = discovery_key(b"peeroxide-m8-interop-test");
    let topic_hex: String = topic.iter().map(|b| format!("{b:02x}")).collect();

    js.join_server(&topic_hex);
    tracing::info!("JS joined topic as server");

    tokio::time::sleep(Duration::from_millis(500)).await;

    let (_task, handle, mut conn_rx) = spawn(rust_config(bs_port)).await?;
    tracing::info!("Rust swarm started");

    handle
        .join(topic, {
            let mut opts = JoinOpts::default();
            opts.server = false;
            opts
        })
        .await?;
    tracing::info!("Rust joined topic as client");

    let mut conn = tokio::time::timeout(Duration::from_secs(30), conn_rx.recv())
        .await
        .map_err(|_| "timed out waiting for SwarmConnection")?
        .ok_or("conn_rx closed without delivering a connection")?;

    tracing::info!(
        remote_pk = hex::encode(conn.remote_public_key()),
        is_initiator = conn.is_initiator,
        "Rust received SwarmConnection"
    );

    assert!(conn.is_initiator, "Rust should be the initiator (client)");

    let connected_event = js.wait_event("connected");
    tracing::info!("JS saw connection: {connected_event}");

    let data = tokio::time::timeout(Duration::from_secs(10), conn.peer.stream.read())
        .await
        .map_err(|_| "timed out reading from encrypted stream")?
        .map_err(|e| format!("read error: {e}"))?
        .ok_or("stream closed without data")?;

    let msg = String::from_utf8_lossy(&data);
    tracing::info!(msg = %msg, "Rust read message from JS");
    assert_eq!(msg, "hello from node", "unexpected message from JS");

    conn.peer.stream.send(b"unordered from rust").await?;
    js.wait_event_payload("message", &hex::encode(b"unordered from rust"));

    conn.peer.stream.try_send(b"try unordered from rust")?;
    js.wait_event_payload("message", &hex::encode(b"try unordered from rust"));

    js.send_unordered(b"unordered from node");
    let unordered = tokio::time::timeout(Duration::from_secs(10), conn.peer.stream.recv_message())
        .await
        .map_err(|_| "timed out waiting for Node unordered message")??
        .ok_or("unordered message channel closed")?;
    assert_eq!(unordered, b"unordered from node");

    js.try_send_unordered(b"try unordered from node");
    let unordered = tokio::time::timeout(Duration::from_secs(10), conn.peer.stream.recv_message())
        .await
        .map_err(|_| "timed out waiting for Node trySend message")??
        .ok_or("unordered message channel closed")?;
    assert_eq!(unordered, b"try unordered from node");

    handle.destroy().await?;
    drop(js);

    Ok(())
}

#[tokio::test]
#[ignore = "requires pinned Node oracle dependencies in crates/peeroxide/tests/node"]
async fn rust_join_peer_connects_to_js_listener() -> Result<(), Box<dyn std::error::Error>> {
    let mut js = JsSwarm::start();
    let (bs_port, server_pk_hex) = js.read_ready();
    js.listen();

    let server_pk_vec = hex::decode(server_pk_hex)?;
    let server_pk: [u8; 32] = server_pk_vec
        .try_into()
        .map_err(|_| "JS public key was not 32 bytes")?;

    let (_task, handle, mut conn_rx) = spawn(rust_config(bs_port)).await?;
    handle.join_peer(server_pk).await?;

    let conn = tokio::time::timeout(Duration::from_secs(30), conn_rx.recv())
        .await
        .map_err(|_| "timed out waiting for explicit Rust→JS connection")?
        .ok_or("connection channel closed")?;
    assert!(conn.is_initiator);
    assert_eq!(conn.remote_public_key(), &server_pk);

    handle.destroy().await?;
    drop(js);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires pinned Node oracle dependencies in crates/peeroxide/tests/node"]
async fn js_join_peer_connects_to_rust_listener() -> Result<(), Box<dyn std::error::Error>> {
    let mut js = JsSwarm::start();
    let (bs_port, _) = js.read_ready();

    let (_task, handle, mut conn_rx) = spawn(rust_config(bs_port)).await?;
    handle.listen().await?;
    let rust_pk_hex = hex::encode(handle.key_pair().public_key);
    let found = js.find_peer(&rust_pk_hex);
    assert!(
        found["replies"].as_array().is_some_and(|replies| replies
            .iter()
            .any(|reply| { reply["publicKey"].as_str() == Some(rust_pk_hex.as_str()) })),
        "JS DHT could not resolve Rust listener announcement: {found}"
    );
    js.join_peer(&rust_pk_hex);

    let mut conn = tokio::time::timeout(Duration::from_secs(30), conn_rx.recv())
        .await
        .map_err(|_| "timed out waiting for explicit JS→Rust connection")?
        .ok_or("connection channel closed")?;
    assert!(!conn.is_initiator);

    let connected = js.wait_event("connected");
    assert_eq!(connected["remotePk"].as_str(), Some(rust_pk_hex.as_str()));
    assert_eq!(connected["isInitiator"].as_bool(), Some(true));

    let data = tokio::time::timeout(Duration::from_secs(10), conn.peer.stream.read())
        .await
        .map_err(|_| "timed out reading explicit JS→Rust payload")??
        .ok_or("explicit JS→Rust stream closed without data")?;
    assert_eq!(data.as_slice(), b"hello from node");

    handle.destroy().await?;
    drop(js);
    Ok(())
}

#[tokio::test]
#[ignore = "requires pinned Node oracle dependencies in crates/peeroxide/tests/node"]
async fn rust_listener_unannounces_on_destroy() -> Result<(), Box<dyn std::error::Error>> {
    let mut js = JsSwarm::start();
    let (bs_port, _) = js.read_ready();

    let (_task, handle, _conn_rx) = spawn(rust_config(bs_port)).await?;
    handle.listen().await?;
    let rust_pk_hex = hex::encode(handle.key_pair().public_key);

    let before = js.find_peer(&rust_pk_hex);
    assert!(
        before["replies"]
            .as_array()
            .is_some_and(|replies| !replies.is_empty()),
        "Rust listener was not announced before destroy: {before}"
    );

    handle.destroy().await?;

    let after = js.find_peer(&rust_pk_hex);
    assert!(
        after["replies"]
            .as_array()
            .is_some_and(|replies| replies.is_empty()),
        "Rust listener remained announced after destroy: {after}"
    );

    drop(js);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires pinned Node oracle dependencies in crates/peeroxide/tests/node"]
async fn rust_topic_server_accepts_js_client() -> Result<(), Box<dyn std::error::Error>> {
    let mut js = JsSwarm::start();
    let (bs_port, _) = js.read_ready();

    let (_task, handle, mut conn_rx) = spawn(rust_config(bs_port)).await?;
    let topic = discovery_key(b"peeroxide-hyperswarm-rust-server");
    let topic_hex = hex::encode(topic);
    let mut opts = JoinOpts::default();
    opts.client = false;
    handle.join(topic, opts).await?;
    handle.flush().await?;

    js.join_client(&topic_hex);

    let mut conn = tokio::time::timeout(Duration::from_secs(30), conn_rx.recv())
        .await
        .map_err(|_| "timed out waiting for JS→Rust topic connection")?
        .ok_or("connection channel closed")?;
    assert!(!conn.is_initiator);

    let connected = js.wait_event("connected");
    assert_eq!(connected["isInitiator"].as_bool(), Some(true));

    let data = tokio::time::timeout(Duration::from_secs(10), conn.peer.stream.read())
        .await
        .map_err(|_| "timed out reading JS→Rust topic payload")??
        .ok_or("JS→Rust topic stream closed without data")?;
    assert_eq!(data.as_slice(), b"hello from node");

    handle.destroy().await?;
    drop(js);
    Ok(())
}

#[tokio::test]
#[ignore = "requires pinned Node oracle dependencies in crates/peeroxide/tests/node"]
async fn rust_client_reconnects_after_js_closes_connection()
-> Result<(), Box<dyn std::error::Error>> {
    let mut js = JsSwarm::start();
    let (bs_port, _) = js.read_ready();
    let topic = discovery_key(b"peeroxide-hyperswarm-reconnect");
    let topic_hex = hex::encode(topic);
    js.join_server(&topic_hex);

    let mut config = rust_config(bs_port);
    config.backoffs = Some([
        Duration::from_millis(100),
        Duration::from_millis(200),
        Duration::from_millis(300),
        Duration::from_millis(400),
    ]);
    config.jitter = Duration::ZERO;
    let (_task, handle, mut conn_rx) = spawn(config).await?;
    let mut opts = JoinOpts::default();
    opts.server = false;
    handle.join(topic, opts).await?;

    let first = tokio::time::timeout(Duration::from_secs(30), conn_rx.recv())
        .await
        .map_err(|_| "timed out waiting for first Rust→JS connection")?
        .ok_or("connection channel closed")?;
    assert!(first.is_initiator);

    js.close_connections();

    let second = tokio::time::timeout(Duration::from_secs(30), conn_rx.recv())
        .await
        .map_err(|_| "timed out waiting for Rust reconnect")?
        .ok_or("connection channel closed before reconnect")?;
    assert!(second.is_initiator);
    assert_eq!(second.remote_public_key(), first.remote_public_key());

    handle.destroy().await?;
    drop(js);
    Ok(())
}
