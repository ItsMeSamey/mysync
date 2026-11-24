//! Run explicitly against your own Provider:
//! cargo run -p centeral-sdk --example browser_settings -- APP_ID RESOURCE_ID [GROUP_ID]
//! Creates an application resource; a supplied group is explicitly shared.
use centeral_sdk::Client;
use centeral_sdk::protocol::{ResourceKey, ResourceKind, ResourceRegistration};
use centeral_sdk::sync_point::{SyncPointDescriptor, SyncPointKind};
use std::collections::BTreeMap;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !(2..=3).contains(&args.len()) {
        return Err("usage: browser_settings APP_ID RESOURCE_ID [GROUP_ID]".into());
    }
    let app_id = &args[0];
    let resource_id = &args[1];
    let client = Client::connect(app_id).await?;
    client
        .register_app("Browser settings example", Vec::new())
        .await?;
    let mut registration = ResourceRegistration {
        id: resource_id.clone(),
        display_name: "Extension settings".into(),
        kind: ResourceKind::KeyValue,
        metadata: BTreeMap::new(),
    };
    let descriptor = SyncPointDescriptor {
        id: resource_id.clone(),
        display_name: "Extension settings".into(),
        kind: SyncPointKind::Configuration,
        schema_version: 1,
        resources: vec![ResourceKey {
            app_id: app_id.clone(),
            resource_id: resource_id.clone(),
        }],
    };
    descriptor.attach_to_registration(app_id, &mut registration)?;
    let record = client
        .register_resource(
            registration.id,
            registration.display_name,
            registration.kind,
            registration.metadata,
        )
        .await?;
    if SyncPointDescriptor::from_resource(&record)?.as_ref() != Some(&descriptor) {
        return Err(
            "resource already exists with different metadata; choose a new resource ID".into(),
        );
    }
    // Store separate settings so concurrent edits to distinct settings merge.
    // This uses demonstration values, never reads a real browser profile.
    let key = "extensions/example-extension/settings/theme";
    client
        .kv_put(resource_id, key, serde_json::to_vec("system")?)
        .await?;
    if let Some(group_id) = args.get(2) {
        // Existing group membership determines read/write authority. No group
        // or member is created, and no unknown account is auto-approved.
        client
            .share_resource_if_current(group_id, resource_id, &record.public_key)
            .await?;
    }
    let saved = client.kv_get(resource_id, key).await?;
    if saved.as_deref() != Some(serde_json::to_vec("system")?.as_slice()) {
        return Err(
            "setting readback differs; another permitted writer may have changed it".into(),
        );
    }
    println!("Setting saved. Configuration sync point registered; no browser data was read.");
    Ok(())
}
