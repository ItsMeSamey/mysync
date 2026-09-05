#[path = "../../tests/node_runtime.rs"]
mod node_runtime;

use libudx::UdxRuntime;
use peeroxide::{SwarmConfig, spawn};
use peeroxide_dht::hyperdht::{self, HyperDhtConfig, HyperDhtHandle};
use peeroxide_dht::rpc::DhtConfig;
use serde_json::{Value, json};
use std::process::Command;
use std::time::Duration;

fn node_reference() -> Value {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../tests/node/hyperswarm-state-oracle.js");
    let output = Command::new(node_runtime::node_runtime())
        .arg(script)
        .output()
        .expect("run Hyperswarm state oracle");
    assert!(
        output.status.success(),
        "Hyperswarm state oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("valid Hyperswarm state JSON")
}

async fn spawn_dht(
    runtime: &UdxRuntime,
    bootstrap: Vec<String>,
    persistent: bool,
) -> (
    tokio::task::JoinHandle<Result<(), peeroxide_dht::hyperdht::HyperDhtError>>,
    HyperDhtHandle,
) {
    let mut rpc = DhtConfig::default();
    rpc.host = "127.0.0.1".into();
    rpc.port = 0;
    rpc.bootstrap = bootstrap;
    rpc.firewalled = !persistent;
    rpc.ephemeral = Some(!persistent);
    let mut config = HyperDhtConfig::default();
    config.dht = rpc;
    config.network_watch_interval = None;
    let (task, handle, _events) = hyperdht::spawn(runtime, config).await.unwrap();
    (task, handle)
}

#[tokio::test]
async fn injected_dht_and_live_collections_match_hyperswarm_4_17() {
    let expected = node_reference();

    let bootstrap_runtime = UdxRuntime::new().unwrap();
    let (bootstrap_task, bootstrap) = spawn_dht(&bootstrap_runtime, vec![], true).await;
    bootstrap.bootstrapped().await.unwrap();
    let bootstrap_addr = format!("127.0.0.1:{}", bootstrap.local_port().await.unwrap());

    let node1_runtime = UdxRuntime::new().unwrap();
    let node2_runtime = UdxRuntime::new().unwrap();
    let (node1_task, node1) = spawn_dht(&node1_runtime, vec![bootstrap_addr.clone()], true).await;
    let (node2_task, node2) = spawn_dht(&node2_runtime, vec![bootstrap_addr.clone()], true).await;
    node1.bootstrapped().await.unwrap();
    node2.bootstrapped().await.unwrap();

    let server_runtime = UdxRuntime::new().unwrap();
    let client_runtime = UdxRuntime::new().unwrap();
    let (server_dht_task, server_dht) =
        spawn_dht(&server_runtime, vec![bootstrap_addr.clone()], false).await;
    let (client_dht_task, client_dht) =
        spawn_dht(&client_runtime, vec![bootstrap_addr], false).await;
    server_dht.bootstrapped().await.unwrap();
    client_dht.bootstrapped().await.unwrap();

    let mut server_config = SwarmConfig::default();
    server_config.dht_instance = Some(server_dht.clone());
    let mut client_config = SwarmConfig::default();
    client_config.dht_instance = Some(client_dht.clone());
    let (server_task, server, _server_rx) = spawn(server_config).await.unwrap();
    let (client_task, client, mut client_rx) = spawn(client_config).await.unwrap();

    let peers = client.peers();
    let connections = client.connections();
    let same_server_dht = server.dht().is_same_instance(&server_dht);
    let same_client_dht = client.dht().is_same_instance(&client_dht);
    let initial = json!({
        "peers": peers.len().await.unwrap(),
        "connections": connections.len().await.unwrap()
    });

    server.listen().await.unwrap();
    client
        .join_peer(server.key_pair().public_key)
        .await
        .unwrap();
    let connection = tokio::time::timeout(Duration::from_secs(8), client_rx.recv())
        .await
        .expect("Rust Hyperswarm connection timeout")
        .expect("connection channel closed");
    let connected = json!({
        "peers": peers.len().await.unwrap(),
        "connections": connections.len().await.unwrap()
    });

    let live = connections
        .get(connection.remote_public_key())
        .await
        .unwrap()
        .expect("live connection entry");
    live.destroy();
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if connections.is_empty().await.unwrap() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("connection removal should become visible");
    let closed = json!({
        "peers": peers.len().await.unwrap(),
        "connections": connections.len().await.unwrap()
    });

    client.destroy().await.unwrap();
    let client_dht_destroyed = client_dht.destroyed();
    server.destroy().await.unwrap();
    let server_dht_destroyed = server_dht.destroyed();

    let actual = json!({
        "sameServerDht": same_server_dht,
        "sameClientDht": same_client_dht,
        "initial": initial,
        "connected": connected,
        "closed": closed,
        "clientDhtDestroyed": client_dht_destroyed,
        "serverDhtDestroyed": server_dht_destroyed
    });
    assert_eq!(actual, expected);

    client_task.await.unwrap();
    server_task.await.unwrap();
    client_dht_task.await.unwrap().unwrap();
    server_dht_task.await.unwrap().unwrap();
    node2.destroy().await.unwrap();
    node1.destroy().await.unwrap();
    bootstrap.destroy().await.unwrap();
    node2_task.await.unwrap().unwrap();
    node1_task.await.unwrap().unwrap();
    bootstrap_task.await.unwrap().unwrap();
}
