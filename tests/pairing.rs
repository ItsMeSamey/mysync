//! End-to-end device pairing over the real public HyperDHT network.
//! Exercises the same canonical invite + high-level pairing API used by UIs.

use centeral::service;
use centeral_sdk::Client;
use peeroxide::KeyPair;
use std::time::Duration;

const ACCOUNT_SEED: [u8; 32] = [77; 32];

#[tokio::test]
#[ignore = "requires access to the public HyperDHT bootstrap nodes"]
async fn desktop_and_temporary_peer_complete_device_pairing() {
    let temp_dir = tempfile::tempdir().unwrap();
    let base = temp_dir.path().to_path_buf();
    let endpoint = temp_dir.path().join("endpoint.json");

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
    let payload = invite.pairing_payload().unwrap();

    // This is the exact high-level join half used by desktop and Android.
    let pairing_task = tokio::spawn(async move {
        service::request_device_pairing(&payload, "Pixel 9", "Android").await
    });

    let pairing_id = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let snapshot = service::load_ui_snapshot_with_seed(&base, &ACCOUNT_SEED).unwrap();
            if let Some(request) = snapshot.device_pairing_requests.first() {
                assert_eq!(request.device_name, "Pixel 9");
                assert_eq!(request.platform, "Android");
                return request.id.clone();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("pairing approval request never reached inviter");

    client
        .respond_to_device_pairing(&pairing_id, true)
        .await
        .unwrap();

    let pairing = tokio::time::timeout(Duration::from_secs(60), pairing_task)
        .await
        .expect("approved pairing did not complete")
        .expect("pairing task panicked")
        .expect("pairing failed");
    assert_eq!(pairing.account_seed(), ACCOUNT_SEED);
    assert_eq!(pairing.account_keypair().public_key, account_public);
    assert_eq!(pairing.device_id(), pairing_id);
    assert!(
        pairing
            .devices()
            .iter()
            .any(|device| device.id == pairing_id)
    );

    // Final acknowledgement is what consumes the invite on the inviter.
    pairing.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let snapshot = service::load_ui_snapshot_with_seed(&base, &ACCOUNT_SEED).unwrap();
            if snapshot.device_pairing_requests.is_empty()
                && snapshot
                    .devices
                    .iter()
                    .any(|device| device.id == pairing_id)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("pairing commit was not reflected by inviter state");
}
