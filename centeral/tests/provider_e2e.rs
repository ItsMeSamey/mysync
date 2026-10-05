//! End-to-end local application lifecycle through the public Centeral SDK.

use centeral::service;
use centeral_sdk::{
    Client,
    protocol::{ConnectionPolicy, ResourceKind, TunnelTransport},
};
use peeroxide::KeyPair;
use std::collections::BTreeMap;

const APP_ID: &str = "com.centeral.provider-e2e";
const ACCOUNT_SEED: [u8; 32] = [91; 32];

async fn connect(endpoint: &std::path::Path) -> Client {
    Client::connect_to(APP_ID, endpoint).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn provider_sdk_storage_and_restart_work_end_to_end() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("account");
    let endpoint = temp.path().join("endpoint.json");
    let account = KeyPair::from_seed(ACCOUNT_SEED);
    let public_key = hex::encode(account.public_key);

    let runtime = service::start_with_pairing_identity_at(
        base.clone(),
        None,
        Some(public_key.clone()),
        Some(ACCOUNT_SEED),
        &endpoint,
    )
    .await
    .unwrap();
    assert!(runtime.port() > 0);

    let client = connect(&endpoint).await;
    let (identity, policy) = client.identity().await.unwrap();
    assert_eq!(identity, public_key);
    assert_eq!(policy, ConnectionPolicy::Open);
    client
        .register_app(
            "Provider E2E",
            vec!["centeral.management".into(), "centeral.device".into()],
        )
        .await
        .unwrap();

    for (id, name, kind) in [
        ("kv", "KV", ResourceKind::KeyValue),
        ("log", "Log", ResourceKind::AppendOnlyLog),
        ("drive", "Drive", ResourceKind::Hyperdrive),
        ("blob", "Blob", ResourceKind::BlobStore),
    ] {
        client
            .register_resource(id, name, kind, BTreeMap::new())
            .await
            .unwrap();
    }
    assert_eq!(client.list_resources().await.unwrap().len(), 4);

    client.kv_put("kv", "answer", b"42".to_vec()).await.unwrap();
    assert_eq!(
        client.kv_get("kv", "answer").await.unwrap(),
        Some(b"42".to_vec())
    );
    client.log_append("log", b"first".to_vec()).await.unwrap();
    client.log_append("log", b"second".to_vec()).await.unwrap();
    assert_eq!(
        client.log_read("log", 0, 10).await.unwrap(),
        vec![b"first".to_vec(), b"second".to_vec()]
    );

    client
        .file_put("drive", "/docs/readme.txt", b"drive-data".to_vec())
        .await
        .unwrap();
    client
        .file_put("blob", "/blob.bin", vec![1, 2, 3, 4])
        .await
        .unwrap();
    assert_eq!(client.file_list("drive", "/docs").await.unwrap().len(), 1);
    assert_eq!(
        client.file_get("blob", "/blob.bin").await.unwrap(),
        Some(vec![1, 2, 3, 4])
    );

    let group = client.create_group("E2E group").await.unwrap();
    client.share_resource(&group.id, "kv").await.unwrap();
    assert_eq!(client.groups().await.unwrap().len(), 1);
    let tunnel = client
        .register_tunnel("echo", "Echo", TunnelTransport::Tcp, "127.0.0.1", 9)
        .await
        .unwrap();
    assert_eq!(tunnel.id, "echo");
    assert_eq!(client.tunnels().await.unwrap().len(), 1);
    assert!(!client.poll_events(0, 256).await.unwrap().is_empty());

    drop(client);
    drop(runtime);
    tokio::task::yield_now().await;

    let runtime = service::start_with_pairing_identity_at(
        base,
        None,
        Some(public_key),
        Some(ACCOUNT_SEED),
        &endpoint,
    )
    .await
    .unwrap();
    assert!(runtime.port() > 0);
    let client = connect(&endpoint).await;
    assert_eq!(
        client.kv_get("kv", "answer").await.unwrap(),
        Some(b"42".to_vec())
    );
    assert_eq!(
        client.log_read("log", 0, 10).await.unwrap(),
        vec![b"first".to_vec(), b"second".to_vec()]
    );
    assert_eq!(
        client.file_get("drive", "/docs/readme.txt").await.unwrap(),
        Some(b"drive-data".to_vec())
    );
    assert_eq!(
        client.file_get("blob", "/blob.bin").await.unwrap(),
        Some(vec![1, 2, 3, 4])
    );
    assert_eq!(client.groups().await.unwrap().len(), 1);
    assert_eq!(client.tunnels().await.unwrap().len(), 1);

    client.remove_tunnel("echo").await.unwrap();
    client.delete_group(&group.id).await.unwrap();
    client.unregister_app().await.unwrap();
    drop(client);
    drop(runtime);
}
