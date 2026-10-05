use centeral_sdk::Client;
use centeralsync_core::SyncEngine;
use std::path::PathBuf;
use std::time::Duration;

#[tokio::main]
async fn main() {
    let args = std::env::args().collect::<Vec<_>>();
    match args.get(1).map(String::as_str) {
        Some("devices") => {
            let client = Client::connect(centeralsync_core::APP_ID).await.unwrap();
            client.register_app("CenteralSync", vec![]).await.unwrap();
            for device in client.devices().await.unwrap() {
                println!("{}\t{}\t{}\tcurrent={}\trevoked={}", device.id, device.name, device.platform, device.current, device.revoked);
            }
        }
        Some("invite") => {
            let client = Client::connect(centeralsync_core::APP_ID).await.unwrap();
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
            let config = PathBuf::from(&args[2]);
            let folder = PathBuf::from(&args[3]);
            let name = args.get(4).cloned().unwrap_or_else(|| "Live sync".into());
            let mut engine = SyncEngine::open(config).unwrap();
            let set = engine.add_set(name, folder, vec![]).unwrap();
            println!("{}", set.id);
            println!("{:?}", engine.sync(&set.id).await.unwrap());
        }
        Some("attach") => {
            let config = PathBuf::from(&args[2]);
            let folder = PathBuf::from(&args[3]);
            let id = &args[4];
            let mut engine = SyncEngine::open(config).unwrap();
            engine
                .attach_set(id, "LiveRoundTrip", folder, vec![])
                .unwrap();
            println!("{:?}", engine.sync(id).await.unwrap());
        }
        Some("sync") => {
            let mut engine = SyncEngine::open(PathBuf::from(&args[2])).unwrap();
            println!("{:?}", engine.sync(&args[3]).await.unwrap());
        }
        _ => panic!("devices | invite | create CONFIG FOLDER [NAME] | attach CONFIG FOLDER ID | sync CONFIG ID"),
    }
}
