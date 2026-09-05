#[path = "../../tests/node_runtime.rs"]
mod node_runtime;
use node_runtime::node_runtime;

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use libudx::UdxRuntime;
use peeroxide_dht::hyperdht::{ConnectOpts, HyperDhtConfig, KeyPair, spawn};
use peeroxide_dht::rpc::DhtConfig;
use serde_json::Value;

struct NodeRelayServer {
    child: Child,
    bootstrap: String,
    public_key: [u8; 32],
}

impl NodeRelayServer {
    fn spawn() -> Self {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let script = format!("{manifest}/../tests/node/hyperdht-relay-upgrade.js");
        let mut child = Command::new(node_runtime())
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn Node relay-upgrade fixture");
        let stdout = child.stdout.take().expect("Node stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read Node ready line");
        let ready: Value = serde_json::from_str(line.trim()).expect("parse Node ready line");
        assert_eq!(
            ready["ready"].as_bool(),
            Some(true),
            "Node fixture not ready"
        );
        let host = ready["bootstrapHost"].as_str().expect("bootstrap host");
        let port = ready["bootstrapPort"].as_u64().expect("bootstrap port") as u16;
        let pk =
            hex::decode(ready["publicKey"].as_str().expect("public key")).expect("public key hex");
        let public_key: [u8; 32] = pk.try_into().expect("32 byte public key");
        Self {
            child,
            bootstrap: format!("{host}:{port}"),
            public_key,
        }
    }
}

impl Drop for NodeRelayServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_connection_uses_node_relay_then_upgrades_direct() {
    tokio::time::timeout(Duration::from_secs(60), run())
        .await
        .expect("relay-upgrade interop timed out")
        .expect("relay-upgrade interop failed");
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let node = NodeRelayServer::spawn();
    let runtime = UdxRuntime::new()?;

    let mut dht = DhtConfig::default();
    dht.bootstrap = vec![node.bootstrap.clone()];
    dht.port = 0;
    dht.host = "127.0.0.1".to_string();
    dht.ephemeral = Some(true);
    dht.quick_firewall = false;
    dht.firewalled = true;

    let mut config = HyperDhtConfig::default();
    config.dht = dht;
    config.network_watch_interval = None;
    let (task, handle, _server_rx) = spawn(&runtime, config).await?;
    handle.bootstrapped().await?;

    let key_pair = KeyPair::generate();
    let mut opts = ConnectOpts::default();
    opts.local_connection = false;
    let mut connection = handle
        .connect_with_options(&key_pair, node.public_key, &[], &runtime, opts)
        .await?;

    assert!(
        connection.is_relayed(),
        "connection should become usable through the Node blind relay before direct punching wins"
    );

    connection.stream.write(b"before upgrade").await?;
    let echoed = connection.stream.read().await?.ok_or("relay echo closed")?;
    assert_eq!(
        echoed, b"before upgrade",
        "relay path must carry ordered encrypted data"
    );

    tokio::time::timeout(Duration::from_secs(20), async {
        while connection.is_relayed() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| "connection did not upgrade from Node relay to direct")?;

    connection.stream.write(b"after upgrade").await?;
    let echoed = connection
        .stream
        .read()
        .await?
        .ok_or("direct echo closed")?;
    assert_eq!(
        echoed, b"after upgrade",
        "same connection must carry data after direct migration"
    );

    handle.destroy().await?;
    let _ = task.await;
    Ok(())
}
