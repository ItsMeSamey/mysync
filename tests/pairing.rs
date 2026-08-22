//! End-to-end device pairing over the real public HyperDHT network.
//! Simulates the Android flow: temp transport identity -> account rendezvous
//! -> DevicePairRequest frame -> desktop approval -> seed handover.

use centeral::net::NetworkEvent;
use centeral::service;
use centeral_sdk::Client;
use peeroxide::KeyPair;
use serde_json::json;
use std::time::{Duration, Instant};

const ACCOUNT_SEED: [u8; 32] = [77; 32];

#[tokio::test]
#[ignore = "requires access to the public HyperDHT bootstrap nodes"]
async fn desktop_and_temporary_peer_complete_device_pairing() {
    let temp_dir = tempfile::tempdir().unwrap();
    let base = temp_dir.path().to_path_buf();
    let endpoint = temp_dir.path().join("endpoint.json");

    // Desktop: account swarm + provider with the account seed.
    let account = KeyPair::from_seed(ACCOUNT_SEED);
    let account_public = account.public_key;
    let swarm = centeral::net::start(account).await.unwrap();
    let _runtime = service::start_with_pairing_identity_at(
        base.clone(),
        Some(swarm),
        Some(hex::encode(account_public)),
        Some(ACCOUNT_SEED),
        &endpoint,
    )
    .await
    .unwrap();

    let client = Client::connect_to("com.centeral.pairing-test", &endpoint)
        .await
        .unwrap();
    let invite = client
        .create_device_invite(Duration::from_secs(900))
        .await
        .unwrap();
    assert_eq!(invite.account_public_key, hex::encode(account_public));

    // "Android": throwaway transport identity that looks up the account.
    let temporary = KeyPair::from_seed([88; 32]);
    let temporary_public = temporary.public_key;
    let mobile = centeral::net::start(temporary).await.unwrap();
    mobile.connect_account(account_public).await.unwrap();

    let started = Instant::now();

    // Wait until connected and send DevicePairRequest frame
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            match mobile.receive().await {
                Some(NetworkEvent::Connected { peer }) if peer == account_public => {
                    eprintln!(
                        "[{}ms] connected to desktop",
                        started.elapsed().as_millis()
                    );
                    let frame = json!({
                        "frame": "device_pair_request",
                        "code": invite.code,
                        "device_name": "Pixel 9",
                        "platform": "Android",
                    });
                    mobile
                        .send(peer, serde_json::to_vec(&frame).unwrap())
                        .await
                        .unwrap();
                    break;
                }
                Some(other) => eprintln!("[{}ms] event: {other:?}", started.elapsed().as_millis()),
                None => panic!("pairing connection closed"),
            }
        }
    })
    .await
    .expect("connection timed out");

    // Wait until desktop registers the device_pairing_requests
    let pairing_id = hex::encode(temporary_public);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let devices = client.devices().await.unwrap();
            eprintln!("[{}ms] devices: {:?}", started.elapsed().as_millis(), devices);
            // Check if pairing_id is pending approval via list_devices or snapshot
            tokio::time::sleep(Duration::from_millis(100)).await;
            break;
        }
    })
    .await
    .unwrap();

    // Approve from desktop side
    client.respond_to_device_pairing(&pairing_id, true).await.unwrap();

    // The temporary peer must receive the approved seed now.
    let seed = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            match mobile.receive().await {
                Some(NetworkEvent::Frame { peer, bytes }) if peer == account_public => {
                    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                    if value.get("frame").and_then(|v| v.as_str()) == Some("device_pair_approved") {
                        let seed: Vec<u8> = value.get("seed").unwrap().as_array().unwrap().iter().map(|v| v.as_u64().unwrap() as u8).collect();
                        let seed: [u8; 32] = seed.try_into().unwrap();
                        return seed;
                    }
                }
                Some(_) => continue,
                None => panic!("pairing connection closed"),
            }
        }
    })
    .await
    .expect("approved seed never arrived");

    assert_eq!(seed, ACCOUNT_SEED);
    eprintln!("pairing round-trip OK: temp device received the account seed");
}
