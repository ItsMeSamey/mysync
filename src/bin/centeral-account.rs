// SPDX-License-Identifier: GPL-3.0-only
#![forbid(unsafe_code)]
use centeral::{account, service};
use centeral_sdk::{
    Client, EndpointReservation, default_endpoint_path, protocol::DevicePairingReview,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{self, Read},
    time::Duration,
};

type Result<T> = std::result::Result<T, &'static str>;
const CHANGED: &str = "Account or devices changed. Refresh and try again.";
const OFFLINE: &str = "Start the Centeral provider first.";

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Op {
    Status,
    Create,
    Join,
    Invite,
    Accept,
    Deny,
    Rename,
    Revoke,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    op: Op,
    #[serde(default)]
    owner: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    id: String,
}

fn name(value: &str) -> Result<&str> {
    let value = value.trim();
    if value.is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return Err("Enter a device name of up to 256 bytes.");
    }
    Ok(value)
}

async fn run(cmd: Command) -> Result<Value> {
    let dirs = directories::BaseDirs::new().ok_or("Home directory unavailable.")?;
    let file = dirs.config_dir().join("centeral/account.json");
    let exists =
        |path: &std::path::Path| path.try_exists().map_err(|_| "Cannot check local account.");
    let configured = exists(&file)? || exists(&file.with_extension("pairing-pending.json"))?;
    if matches!(cmd.op, Op::Create | Op::Join) {
        if configured {
            return Err("An account already exists. Start the provider.");
        }
        let _reservation = EndpointReservation::reserve(default_endpoint_path())
            .await
            .map_err(|_| "Provider busy or unavailable. Refresh before setup.")?;
        if cmd.op == Op::Create {
            account::create_account()
                .map_err(|_| "Could not create account. Refresh before retrying.")?;
        } else {
            let invite = cmd.code.trim();
            service::validate_pairing_invite(invite).map_err(|_| "Invalid or expired invite.")?;
            service::join_device_over_network(
                invite,
                name(&cmd.name)?,
                std::env::consts::OS,
                &dirs.data_dir().join("centeral"),
            )
            .await
            .map_err(|_| "Could not confirm pairing. Refresh and check the inviting device.")?;
        }
        return Ok(json!({}));
    }

    let client = match Client::connect("com.centeral.desktop.qt").await {
        Ok(client) => client
            .pin_provider_generation()
            .await
            .map_err(|_| OFFLINE)?,
        Err(_) if cmd.op == Op::Status => {
            return Ok(json!({
                "account":"","offline":configured,"owner":"","devices":[],"requests":[]
            }));
        }
        Err(_) => return Err(OFFLINE),
    };
    let revision = || client.desktop_status_revision(None, Duration::ZERO);
    let before = revision().await.map_err(|_| CHANGED)?;
    let (account, _) = client.identity().await.map_err(|_| OFFLINE)?;
    let mut devices = client.devices().await.map_err(|_| CHANGED)?;
    devices.retain(|d| !d.revoked);
    let mut current = devices.iter().filter(|d| d.current);
    let local = &current.next().ok_or(CHANGED)?.id;
    if current.next().is_some() {
        return Err(CHANGED);
    }
    let owner = json!([account, local, before.1]).to_string();
    if cmd.op == Op::Status {
        let reviews = client
            .device_pairing_reviews(&account, local)
            .await
            .map_err(|_| CHANGED)?;
        if before != revision().await.map_err(|_| CHANGED)? {
            return Err(CHANGED);
        }
        let requests: Vec<_> = reviews.requests.iter().map(|r| json!({
            "id":json!(r).to_string(), "short":r.request.id.chars().take(12).collect::<String>(), "name":r.request.device_name, "platform":r.request.platform
        })).collect();
        let devices: Vec<_> = devices
            .iter()
            .map(|d| {
                json!({
                    "id":d.id, "name":d.name, "platform":d.platform, "local":d.current
                })
            })
            .collect();
        return Ok(json!({"account":account,"owner":owner,"offline":false,
            "devices":devices,"requests":requests}));
    }
    if cmd.owner != owner || before != revision().await.map_err(|_| CHANGED)? {
        return Err(CHANGED);
    }
    match cmd.op {
        Op::Invite => {
            let invite = client
                .create_device_invite_exact(&account, local, Duration::from_secs(300))
                .await
                .map_err(|_| "Could not create invite. Check the provider connection.")?;
            return Ok(
                json!({"code":invite.code,"payload":invite.pairing_payload().map_err(|_| CHANGED)?}),
            );
        }
        Op::Accept | Op::Deny => {
            let review: DevicePairingReview = serde_json::from_str(&cmd.id).map_err(|_| CHANGED)?;
            if review.account_public_key != account || &review.current_device_id != local {
                return Err(CHANGED);
            }
            client
                .respond_to_device_pairing_exact(review, cmd.op == Op::Accept)
                .await
                .map_err(|_| "Could not confirm the decision. Refresh the requests.")?;
        }
        Op::Rename | Op::Revoke => {
            let device = devices.iter().find(|d| d.id == cmd.id).ok_or(CHANGED)?;
            if cmd.op == Op::Rename {
                client
                    .rename_device(&device.id, name(&cmd.name)?)
                    .await
                    .map_err(|_| "Could not rename device.")?;
            } else {
                if device.current {
                    return Err("Cannot revoke this device.");
                }
                client
                    .revoke_device(&device.id)
                    .await
                    .map_err(|_| "Could not revoke device.")?;
            }
        }
        _ => unreachable!(),
    }
    Ok(json!({}))
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let result = match serde_json::from_reader(io::stdin().lock().take(128 * 1024)) {
        Ok(cmd) => run(cmd).await,
        Err(_) => Err("Invalid account command."),
    };
    println!("{}", result.unwrap_or_else(|error| json!({"error":error})));
}
