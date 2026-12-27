#[cfg(not(feature = "desktop-provider-owner"))]
fn main() {}
#[cfg(feature = "desktop-provider-owner")]
fn main() {
    fixture::run().unwrap()
}
#[cfg(feature = "desktop-provider-owner")]
mod fixture {
    use centeral_sdk::{
        Client,
        conditional_kv::{KvMutation, KvMutationOutcome, KvMutationTarget},
        protocol::*,
    };
    type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
    const APP: &str = "dev.fixture.replay";
    const RESOURCE: &str = "fixture.replay";
    async fn target(client: &Client, account: &str) -> Result<KvMutationTarget> {
        // Existing registrations can carry other protocols. Never overwrite them.
        let registration = match client.app_registration_binding().await? {
            Some(binding) => binding,
            None => {
                client.register_app("Fixture", vec![]).await?;
                client
                    .app_registration_binding()
                    .await?
                    .ok_or("missing app")?
            }
        };
        registration.validate_for(APP)?;
        if registration.account_public_key != account {
            return Err("account changed".into());
        }
        let resource = client
            .register_resource(
                RESOURCE,
                "Fixture data",
                ResourceKind::KeyValue,
                Default::default(),
            )
            .await?;
        let target = KvMutationTarget {
            registration,
            resource,
        };
        target.validate_for(APP)?;
        Ok(target)
    }
    use centeral::{account, net, service};
    async fn serve() {
        let key = account::load_keypair().unwrap().unwrap();
        let id = account::public_key_hex(&key);
        let path = std::path::PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap())
            .join("centeral/accounts")
            .join(&id);
        let transport = account::load_device_identity(&path).unwrap();
        let network = net::start_for_account(transport, key.public_key)
            .await
            .unwrap();
        let runtime = service::start_for_account(path, Some(network.clone()), id)
            .await
            .unwrap();
        let id = hex::decode(std::env::var("PAIR_ID").unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        let ep: Vec<String> =
            serde_json::from_str(&std::env::var("PAIR_ENDPOINTS").unwrap()).unwrap();
        network.connect_peer_at(id, &ep).await.unwrap();
        println!("ready");
        std::io::stdin().read_line(&mut String::new()).unwrap();
        runtime.shutdown().await;
    }

    #[tokio::main]
    pub async fn run() -> Result<()> {
        if std::env::args().len() == 1 {
            serve().await;
            return Ok(());
        }
        let client = Client::connect(APP)
            .await?
            .pin_provider_generation()
            .await?;
        let (account, _) = client.identity().await?;
        let cmd = std::env::args().nth(1).unwrap();
        if cmd == "events" {
            let mut cursor = 0;
            let mut count = 0;
            let mut latest = 0;
            loop {
                let ev = client.poll_events(cursor, 128).await?;
                if ev.is_empty() {
                    break;
                }
                for e in ev {
                    cursor = e.sequence;
                    if matches!(e.event, Event::ResourceChanged(_)) {
                        count += 1;
                        latest = cursor;
                    }
                }
            }
            println!("events={} cursor={}", count, latest);
            return Ok(());
        }
        if cmd == "stats" {
            for m in client.connection_metrics().await? {
                println!(
                    "tx={} bytes={} rx={}",
                    m.sent_frames, m.sent_frame_bytes, m.received_frames
                );
            }
            return Ok(());
        }
        if cmd == "ready" {
            println!(
                "{}",
                client.kv_get(RESOURCE, "b").await?.is_some()
                    && client.kv_get(RESOURCE, "temp").await?.is_none()
            );
            return Ok(());
        }
        if cmd == "read" {
            assert_eq!(
                client.kv_get(RESOURCE, "800").await?,
                Some(vec![800u32 as u8; 360])
            );
            assert_eq!(client.kv_get(RESOURCE, "temp").await?, None);
            assert_eq!(
                client.kv_get(RESOURCE, "a").await?,
                Some(vec![1498u32 as u8; 360])
            );
            assert_eq!(
                client.kv_get(RESOURCE, "b").await?,
                Some(vec![1499u32 as u8; 360])
            );
            return Ok(());
        }
        assert_eq!(cmd, "seed");
        let t = target(&client, &account).await?;
        for i in 0..1502 {
            let op = if i == 1501 {
                KvMutation::Delete { key: "temp".into() }
            } else {
                KvMutation::Put {
                    key: match i {
                        1500 => "temp".into(),
                        1499 => "b".into(),
                        1498 => "a".into(),
                        _ => i.to_string(),
                    },
                    value: vec![i as u8; 360],
                }
            };
            match op {
                KvMutation::Put { key, value } => client.kv_put(RESOURCE, &key, value).await?,
                KvMutation::Delete { .. } => assert!(matches!(
                    client.kv_mutate_if_current(&t, op).await?,
                    KvMutationOutcome::Applied { .. }
                )),
            }
            if i % 250 == 0 {
                println!("appended {}", i);
            }
        }
        Ok(())
    }
}
