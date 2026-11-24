use centeral_sdk::Client;
use centeralsync_core::{AvailableSet, SyncEngine};
use std::path::PathBuf;
use std::time::Duration;

#[tokio::main]
async fn main() {
    let args = std::env::args().collect::<Vec<_>>();
    match args.get(1).map(String::as_str) {
        Some("devices") => {
            let client = Client::connect(centeralsync_core::APP_ID)
                .await
                .unwrap()
                .pin_provider_generation()
                .await
                .unwrap();
            client.register_app("CenteralSync", vec![]).await.unwrap();
            for device in client.devices().await.unwrap() {
                println!(
                    "{}\t{}\t{}\tcurrent={}\trevoked={}",
                    device.id, device.name, device.platform, device.current, device.revoked
                );
            }
        }
        Some("invite") => {
            let client = Client::connect(centeralsync_core::APP_ID)
                .await
                .unwrap()
                .pin_provider_generation()
                .await
                .unwrap();
            client.register_app("CenteralSync", vec![]).await.unwrap();
            let invite = client
                .create_device_invite(Duration::from_secs(600))
                .await
                .unwrap();
            println!("account={}", invite.account_public_key);
            println!("code={}", invite.code);
            println!("expires={}", invite.expires_at);
            for endpoint in invite.endpoints {
                println!("endpoint={endpoint}");
            }
        }
        Some("create") => {
            let mut engine = SyncEngine::open(PathBuf::from(&args[2])).unwrap();
            let account = engine.discover().await.unwrap().account_id;
            let name = args.get(4).cloned().unwrap_or_else(|| "Live sync".into());
            let set = engine
                .add_set_for_account(&account, name, PathBuf::from(&args[3]), vec![])
                .await
                .unwrap();
            println!("account={account}\n{}", set.id);
            println!("{:?}", engine.sync(&set.id).await.unwrap());
        }
        Some("attach") => {
            let mut engine = SyncEngine::open(PathBuf::from(&args[2])).unwrap();
            let selected = AvailableSet {
                can_write: None,
                id: args[5].clone(),
                name: "LiveRoundTrip".into(),
                account_id: args[4].clone(),
            };
            engine
                .attach_set_for_account(&selected, &selected.name, PathBuf::from(&args[3]), vec![])
                .await
                .unwrap();
            println!("{:?}", engine.sync(&selected.id).await.unwrap());
        }
        Some("confirm") => {
            let mut engine = SyncEngine::open(PathBuf::from(&args[2])).unwrap();
            let expected = engine
                .sets()
                .iter()
                .find(|set| set.id == args[3])
                .expect("unknown sync space")
                .clone();
            assert_eq!(
                expected.local_root,
                PathBuf::from(&args[5]),
                "folder does not match the reviewed attachment"
            );
            let set = engine.confirm_account(&expected, &args[4]).await.unwrap();
            println!(
                "confirmed {} for account {}",
                set.id,
                set.account_id.unwrap()
            );
        }
        Some("list") => {
            let engine = SyncEngine::open(PathBuf::from(&args[2])).unwrap();
            for set in engine.sets() {
                println!(
                    "{}\t{}\t{}\taccount={}",
                    set.id,
                    set.name,
                    set.local_root.display(),
                    set.account_id.as_deref().unwrap_or("unconfirmed")
                );
            }
        }
        Some("remove") => {
            let mut engine = SyncEngine::open(PathBuf::from(&args[2])).unwrap();
            engine.remove_set(&args[3]).unwrap();
        }
        Some("sync") => {
            let mut engine = SyncEngine::open(PathBuf::from(&args[2])).unwrap();
            println!("{:?}", engine.sync(&args[3]).await.unwrap());
        }
        _ => panic!(
            "devices | invite | create CONFIG FOLDER [NAME] | attach CONFIG FOLDER ACCOUNT_ID ID | confirm CONFIG ID ACCOUNT_ID FOLDER | list CONFIG | remove CONFIG ID | sync CONFIG ID"
        ),
    }
}
