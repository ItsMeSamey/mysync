//! Provision just the named disposable folder descriptor. No service startup, sharing or local attachment.
use centeral_sdk::protocol::{ResourceKey, ResourceKind, ResourceRegistration};
use centeral_sdk::sync_point::{SyncPointDescriptor, SyncPointKind};
use centeral_sdk::{Client, Endpoint};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, env, fs};

const APP: &str = "org.example.centeral.syncpointreference.qa";
const NAME: &str = "Sync point reference QA";
fn hex_id(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args().skip(1).collect();
    let [endpoint_path, expected_hash, account, set] = args.as_slice() else {
        return Err("Expected: ENDPOINT_PATH ENDPOINT_SHA256 OWNER_ACCOUNT NEW_SET_ID".into());
    };
    if !hex_id(expected_hash, 64) || !hex_id(account, 64) || !hex_id(set, 32) {
        return Err("Invalid binding".into());
    }
    let endpoint = fs::read(endpoint_path)?;
    if hex::encode(Sha256::digest(&endpoint)) != *expected_hash {
        return Err("Endpoint changed".into());
    }
    let pinned: Endpoint =
        serde_json::from_slice(&endpoint).map_err(|_| "Invalid selected endpoint")?;
    let client = Client::connect_to_endpoint(APP, pinned).await?;
    if client.identity().await?.0 != *account || client.app_registration_binding().await?.is_some()
    {
        return Err(
            "Wrong account or existing reference application; preserve existing records".into(),
        );
    }
    let name = format!("QA app sync {set}");
    let kinds = [
        ("files", ResourceKind::Hyperdrive),
        ("manifest", ResourceKind::KeyValue),
        ("entries", ResourceKind::AppendOnlyLog),
    ];
    let descriptor = SyncPointDescriptor {
        id: set.clone(),
        display_name: name.clone(),
        kind: SyncPointKind::Folder,
        schema_version: 1,
        resources: kinds
            .iter()
            .map(|(suffix, _)| ResourceKey {
                app_id: APP.into(),
                resource_id: format!("sync/{set}/{suffix}"),
            })
            .collect(),
    };
    client.register_app(NAME, vec![]).await?;
    let mut records = Vec::new();
    for (suffix, kind) in kinds {
        if client.identity().await?.0 != *account {
            return Err("Publisher account changed; reconcile partial registration".into());
        }
        let mut item = ResourceRegistration {
            id: format!("sync/{set}/{suffix}"),
            display_name: format!("{name} {suffix}"),
            kind,
            metadata: BTreeMap::from([
                ("centeralsync.set_id".into(), set.clone()),
                ("centeralsync.name".into(), name.clone()),
                ("centeralsync.alpha".into(), "true".into()),
            ]),
        };
        descriptor.attach_to_registration(APP, &mut item)?;
        let record = client
            .register_resource(item.id, item.display_name, item.kind, item.metadata)
            .await?;
        if SyncPointDescriptor::from_resource(&record)?.as_ref() != Some(&descriptor) {
            return Err("Unexpected registered descriptor".into());
        }
        records.push(record);
    }
    println!(
        "{}",
        json!({"account":account,"app_id":APP,"set_id":set,"name":name,"resources":records})
    );
    Ok(())
}
