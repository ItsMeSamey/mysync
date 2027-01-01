/// Real enrolled loopback providers, synthetic local application identities.
#[tokio::test(flavor = "current_thread")]
#[ignore = "explicit isolated two-provider enrollment and transfer"]
async fn gallery_signed_image_and_receipt() {
    use super::local_integration::own_data::gallery_fixture;
    use centeral_sdk::resource_exchange::OwnDataOperation::{Get, Put, Register};
    use sha2::{Digest, Sha256};
    use std::time::Duration;

    let mut pair = SharingHistoryPair::new();
    let outcome = tokio::time::timeout(Duration::from_secs(150), async {
        let seed = rand::random();
        let account = hex::encode(peeroxide::KeyPair::from_seed(seed).public_key);
        linked_device_setup(&mut pair, seed).await?;
        bm_frame_ready(&mut pair, &account).await?;
        let p = hex::encode(pair.swarms[1].local_public_key());
        let d = hex::encode(pair.swarms[2].local_public_key());
        let phone = pair.nodes[0].service.clone();
        let desktop = pair.nodes[1].service.clone();
        let send = |op| gallery_fixture(phone.clone(), &account, true, op);
        let receive = |op| gallery_fixture(desktop.clone(), &account, false, op);
        let id = "account-only-v1:mygallery-images-v1";
        let register = |peer: &str| Register {
            id: id.into(),
            label: format!("MyGallery {peer}"),
        };
        if receive(register(&p)).await?.is_some() {
            return Err("desktop created archive".to_string());
        }
        send(register(&d)).await?.ok_or("phone registration")?;
        while receive(register(&p)).await?.is_none() {
            pair.drive().await?;
        }
        if send(register(&p)).await.is_ok() || receive(register(&"0".repeat(64))).await.is_ok() {
            return Err("invalid pairing accepted".into());
        }
        let image = b"\x89PNG\r\n\x1a\nowned synthetic bytes";
        let digest = hex::encode(Sha256::digest(image));
        let manifest = format!("1 {digest} {}", image.len()).into_bytes();
        let put = |key: String, bytes: &[u8]| Put {
            id: id.into(),
            key,
            value: bytes.to_vec(),
        };
        let get = |key: &str| Get {
            id: id.into(),
            key: key.into(),
        };
        let receipt = format!("stored.{d}.{digest}");
        if send(put(receipt.clone(), &manifest)).await.is_ok() {
            return Err("phone forged receipt".into());
        }
        for (key, bytes) in [
            (format!("part.{digest}.0"), image.as_slice()),
            (format!("image.{p}.0"), manifest.as_slice()),
            (format!("head.{p}"), b"1 0".as_slice()),
        ] {
            send(put(key.clone(), bytes)).await?.ok_or("write")?;
            send(put(key.clone(), bytes)).await?.ok_or("retry")?;
            loop {
                if let Some(actual) = receive(get(&key)).await? {
                    if actual != bytes {
                        return Err("image record changed".into());
                    }
                    break;
                }
                pair.drive().await?;
            }
        }
        receive(put(receipt.clone(), &manifest))
            .await?
            .ok_or("receipt")?;
        loop {
            if let Some(value) = send(get(&receipt)).await? {
                if value != manifest {
                    return Err("receipt changed".into());
                }
                break;
            }
            pair.drive().await?;
        }
        Ok::<_, String>(())
    })
    .await;
    let cleanup = pair.shutdown().await;
    outcome.unwrap().unwrap();
    cleanup.unwrap();
}
