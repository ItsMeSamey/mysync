//! Demonstrates a configuration sync point without reading a browser profile.
//! Run explicitly against your own Provider with a dedicated example APP_ID:
//! extension_settings APP_ID EXPECTED_ACCOUNT EXTENSION_ID --setup-only
//! extension_settings APP_ID EXPECTED_ACCOUNT EXTENSION_ID SETTING JSON_VALUE [GROUP_ID]
//! Setup alone leaves settings and grants untouched. With SETTING, writes the selected value. A supplied
//! group is shared only after a separate interactive scope confirmation.
use centeral_sdk::Client;
use centeral_sdk::protocol::{
    ExpectedResourceIdentity, GroupRole, ResourceKey, ResourceKind, ResourceRegistration,
};
use centeral_sdk::sync_point::{SyncPointDescriptor, SyncPointKind};
use std::collections::BTreeMap;
use std::io::{self, Write};

const USAGE: &str = "usage: extension_settings APP_ID EXPECTED_ACCOUNT EXTENSION_ID (--setup-only | SETTING JSON_VALUE [GROUP_ID])";

struct SettingWrite<'a> {
    key: &'a str,
    value: serde_json::Value,
    group: Option<&'a str>,
}

fn requested_write(
    args: &[String],
) -> Result<Option<SettingWrite<'_>>, Box<dyn std::error::Error>> {
    match args {
        [flag] if flag == "--setup-only" => Ok(None),
        [key, json, ..] if (2..=3).contains(&args.len()) && !key.is_empty() => {
            Ok(Some(SettingWrite {
                key,
                value: serde_json::from_str(json)?,
                group: args.get(2).map(String::as_str),
            }))
        }
        _ => Err(USAGE.into()),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        return Err(USAGE.into());
    }
    let (app_id, expected_account, extension_id) = (&args[0], &args[1], &args[2]);
    let write = requested_write(&args[3..])?;
    if expected_account.len() != 64
        || !expected_account
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(
            "EXPECTED_ACCOUNT must be the 64-hex public account ID copied from Centeral".into(),
        );
    }
    if extension_id.is_empty() {
        return Err("EXTENSION_ID must be nonempty".into());
    }
    let client = Client::connect(app_id)
        .await?
        .pin_provider_generation()
        .await?;
    let (account, _) = client.identity().await?;
    if !account.eq_ignore_ascii_case(expected_account) {
        return Err("The active account differs; no registration or setting was changed".into());
    }
    // A real integration supplies its own registration name and supported protocols.
    // This example owns the dedicated APP_ID passed on the command line.
    let app_name = "Extension settings example";
    let existing = if write.is_none() {
        client.app_registration_binding().await?
    } else {
        None
    };
    if let Some(binding) = existing {
        if !binding
            .account_public_key
            .eq_ignore_ascii_case(expected_account)
            || binding.app.display_name != app_name
            || !binding.app.protocols.is_empty()
        {
            return Err("Existing app registration differs; inspect it before setup".into());
        }
    } else {
        client.register_app(app_name, Vec::new()).await?;
    }
    let resource_id = format!("extension/{extension_id}/settings");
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
    // Registration is idempotent, not a metadata overwrite/migration operation.
    if SyncPointDescriptor::from_resource(&record)?.as_ref() != Some(&descriptor) {
        return Err(
            "Existing resource metadata differs; inspect it instead of overwriting it".into(),
        );
    }
    let Some(SettingWrite {
        key: setting,
        value,
        group,
    }) = write
    else {
        println!("Settings resource ready: {}", record.public_key);
        return Ok(());
    };
    let access = client
        .resource_access(&resource_id, &record.public_key)
        .await?;
    if !access.can_write {
        return Err("This account currently has no write access to that resource".into());
    }
    // One setting per key: unrelated settings can merge independently.
    // The Provider reauthorizes this write; the access snapshot is not a lease.
    client
        .kv_put(&resource_id, setting, serde_json::to_vec(&value)?)
        .await?;
    match client.kv_get(&resource_id, setting).await? {
        Some(bytes) => println!(
            "Current value: {}",
            serde_json::from_slice::<serde_json::Value>(&bytes)?
        ),
        None => println!(
            "The setting is currently absent; another permitted writer may have removed it."
        ),
    }
    if let Some(group_id) = group {
        let review = client.group_access_snapshot(group_id).await?;
        println!(
            "Share resource {:?} / {:?} with group {:?} ({})?",
            app_id, resource_id, review.group.name, review.group.id
        );
        println!("Resource public key: {}", record.public_key);
        println!(
            "Existing group resources ({}):",
            review.group.resources.len()
        );
        for resource in &review.group.resources {
            println!("  {:?} / {:?}", resource.app_id, resource.resource_id);
        }
        println!("Group members:");
        for member in &review.group.members {
            let role = match member.role {
                GroupRole::Spectator => "Read only",
                GroupRole::Member => "Read & write",
                GroupRole::Admin => "Admin (read/write and manage group)",
            };
            println!("  {}: {role}", member.public_key);
        }
        println!(
            "Roles apply to every resource in this group. Future members receive this resource too. Other group grants remain effective."
        );
        print!("Type share followed by the group ID to confirm: ");
        io::stdout().flush()?;
        let mut confirmation = String::new();
        io::stdin().read_line(&mut confirmation)?;
        if confirmation.trim() != format!("share {}", review.group.id) {
            println!(
                "Sharing cancelled. The setting write remains; no grant was added by this step."
            );
            return Ok(());
        }
        // The retained revision binds the actual reviewed audience/roles. Never
        // replace it and retry silently if another admin changes the group.
        client
            .share_resources_if_current(
                group_id,
                &review.revision,
                &[ExpectedResourceIdentity {
                    resource_id,
                    expected_public_key: record.public_key,
                }],
            )
            .await?;
        println!("Group grant applied.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_has_no_write_and_explicit_null_remains_a_write() {
        assert!(requested_write(&["--setup-only".into()]).unwrap().is_none());
        let args = ["note".into(), "null".into(), "group".into()];
        let write = requested_write(&args).unwrap().unwrap();
        assert_eq!(write.key, "note");
        assert!(write.value.is_null());
        assert_eq!(write.group, Some("group"));
    }
}
