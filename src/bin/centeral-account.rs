// SPDX-License-Identifier: MIT
#![forbid(unsafe_code)]
#[path = "account/apps.rs"]
mod apps;
#[path = "../app/managed_app_removal_store.rs"]
mod removal_store;
use centeral::{account, service};
use centeral_sdk::{
    Client, EndpointReservation, default_endpoint_path,
    protocol::{DevicePairingReview, DeviceRecord},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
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
    Apps,
    Registrations,
    RemoveApp,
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
    #[serde(default)]
    registration: String,
}

fn name(value: &str) -> Result<&str> {
    let value = value.trim();
    if value.is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return Err("Enter a device name of up to 256 bytes.");
    }
    Ok(value)
}

fn public_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

async fn roster(client: &Client) -> Result<(String, Vec<DeviceRecord>)> {
    let (account, _) = client.identity().await.map_err(|_| OFFLINE)?;
    let mut devices = client.devices().await.map_err(|_| CHANGED)?;
    devices.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    if !public_id(&account)
        || devices
            .iter()
            .any(|d| !public_id(&d.id) || d.current && d.revoked)
        || devices.windows(2).any(|pair| pair[0].id == pair[1].id)
        || devices.iter().filter(|d| d.current).count() != 1
    {
        return Err(CHANGED);
    }
    devices.retain(|d| !d.revoked);
    // Heartbeats are unrelated to the names and device memberships under review.
    for d in &mut devices {
        d.last_seen_at = 0;
    }
    Ok((account, devices))
}

async fn revision(client: &Client) -> Result<u64> {
    #[cfg(target_os = "linux")]
    return client
        .desktop_status_revision(None, Duration::ZERO)
        .await
        .map(|(_, owner)| owner)
        .map_err(|_| CHANGED);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = client;
        Ok(0)
    }
}

async fn run(cmd: Command) -> Result<Value> {
    let dirs = directories::BaseDirs::new().ok_or("Home directory unavailable.")?;
    let file = dirs.config_dir().join("centeral/account.json");
    let exists =
        |path: &std::path::Path| path.try_exists().map_err(|_| "Cannot check local account.");
    let configured = || -> Result<bool> {
        Ok(exists(&file)? || exists(&file.with_extension("pairing-pending.json"))?)
    };
    if matches!(cmd.op, Op::Create | Op::Join) {
        let _reservation = EndpointReservation::reserve(default_endpoint_path())
            .await
            .map_err(|_| "Provider busy or unavailable. Refresh before setup.")?;
        if configured()? {
            return Err("An account already exists. Start the provider.");
        }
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

    let source = match Client::connect("com.centeral.desktop.qt").await {
        Ok(source) => source,
        Err(_) if cmd.op == Op::Status => {
            let offline = configured()?;
            return Ok(
                json!({"account":"","offline":offline,"pairing":false,"owner":"","devices":[],"requests":[]}),
            );
        }
        Err(_) => return Err(OFFLINE),
    };
    let client = source
        .pin_provider_generation()
        .await
        .map_err(|_| OFFLINE)?;
    let before = revision(&client).await?;
    let (account, devices) = roster(&client).await?;
    let local = &devices.iter().find(|d| d.current).ok_or(CHANGED)?.id;
    let owner = hex::encode(Sha256::digest(
        serde_json::to_vec(&(&account, &devices, before)).map_err(|_| CHANGED)?,
    ));
    let current = async || -> Result<()> {
        let (now, active) = roster(&client).await?;
        if account != now
            || devices != active
            || before != revision(&client).await?
            || !client.shares_pinned_provider_generation(
                &source
                    .pin_provider_generation()
                    .await
                    .map_err(|_| CHANGED)?,
            )
        {
            return Err(CHANGED);
        }
        Ok(())
    };
    if cmd.op == Op::Status {
        let reviews = client
            .device_pairing_reviews(&account, local)
            .await
            .map_err(|_| CHANGED)?;
        if reviews.account_public_key != account || &reviews.current_device_id != local {
            return Err(CHANGED);
        }
        current().await?;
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
            "devices":devices,"requests":requests,"pairing":reviews.network_available}));
    }
    if cmd.owner != owner {
        return Err(CHANGED);
    }
    current().await?;
    match cmd.op {
        Op::Apps | Op::Registrations | Op::RemoveApp => {
            let expected_account = account.clone();
            let root = dirs
                .data_dir()
                .join("centeral")
                .join("accounts")
                .join(&expected_account);
            let snapshot = tokio::task::spawn_blocking(move || {
                service::load_ui_snapshot_for_account(&root, &expected_account)
            })
            .await
            .map_err(|_| "Could not read app data inventory.")?
            .map_err(|_| "Could not read app data inventory.")?;
            if snapshot.local_public_key != account {
                return Err(CHANGED);
            }
            current().await?;
            if cmd.op == Op::Apps {
                return Ok(json!({"personal_apps": snapshot.personal_apps}));
            }
            let mut rows = Vec::new();
            for app in snapshot
                .apps
                .iter()
                .filter(|app| !service::is_transport_app(&app.id)
                    && !matches!(app.id.as_str(), "org.smallthingz.centeral.notifications" | "org.smallthingz.mypass.probe"))
            {
                if cmd.op == Op::RemoveApp && app.id != cmd.id {
                    continue;
                }
                let reviewed = apps::registered(&client, &account, app).await;
                if cmd.op == Op::RemoveApp {
                    let (peer, binding, digest) = reviewed?;
                    if digest != cmd.registration {
                        return Err(CHANGED);
                    }
                    current().await?;
                    apps::remove(dirs.config_dir().join("centeral"), peer, binding).await?;
                    return Ok(json!({}));
                }
                // A legacy or concurrently changing binding is visible but cannot be removed.
                let digest = reviewed.ok().map(|(_, _, digest)| digest);
                rows.push(json!({"id":app.id,"display_name":app.display_name,"registration":digest}));
            }
            if cmd.op == Op::RemoveApp {
                return Err(CHANGED);
            }
            current().await?;
            return Ok(json!({"registered_apps":rows}));
        }
        Op::Invite => {
            let invite = client
                .create_device_invite_exact(&account, local, Duration::from_secs(300))
                .await
                .map_err(|_| "Could not create invite. Check the provider connection.")?;
            current().await?;
            return Ok(
                json!({"code":invite.code,"expires_ms":invite.expires_at,"payload":invite.pairing_payload().map_err(|_| CHANGED)?}),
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

/// One-off reviewed source. The caller launches this existing native owner
/// helper with stdin bound to the already selected regular file descriptor.
/// No filename/path or provider token can be supplied as an authority.
#[cfg(target_os = "linux")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendFileCommand {
    owner: String,
    review: String,
    offer_id: String,
    account: String,
    device: String,
    name: String,
    size: u64,
    sha256: String,
}
#[cfg(target_os = "linux")]
async fn send_file(cmd: SendFileCommand) -> Result<()> {
    let source = Client::connect("com.centeral.desktop.qt").await.map_err(|_| OFFLINE)?;
    let pinned = source.pin_provider_generation().await.map_err(|_| OFFLINE)?;
    let before = revision(&pinned).await?;
    let (account, devices) = roster(&pinned).await?;
    let owner = hex::encode(Sha256::digest(
        serde_json::to_vec(&(&account, &devices, before)).map_err(|_| CHANGED)?,
    ));
    let peer = devices.iter().find(|d| !d.current && !d.revoked && d.id == cmd.device)
        .ok_or(CHANGED)?;
    if cmd.owner != owner || cmd.account != account ||
        roster(&pinned).await? != (account.clone(), devices.clone()) ||
        before != revision(&pinned).await? ||
        !pinned.shares_pinned_provider_generation(&source.pin_provider_generation().await.map_err(|_| CHANGED)?) {
        return Err(CHANGED);
    }
    let fd = rustix::io::dup(std::io::stdin()).map_err(|_| "No original source descriptor")?;
    let file = std::fs::File::from(fd);
    centeral::direct_file_sender::send_reviewed_descriptor(
        &pinned, &owner, &cmd.review, account, peer.id.clone(), peer.added_at, cmd.offer_id,
        cmd.name, cmd.size, cmd.sha256, file,
        |receipt| println!("{}", json!({"transfer": receipt})),
    ).await.map_err(|_| "The original transfer did not settle. Check its retained receipt before another send.")
}

/// Metadata-only file target inventory. It intentionally does not query
/// pairing requests or expose any resources, filenames, or peer grants.
#[cfg(target_os = "linux")]
async fn file_roster() -> Result<()> {
    let source = Client::connect("com.centeral.desktop.qt").await.map_err(|_| OFFLINE)?;
    let client = source.pin_provider_generation().await.map_err(|_| OFFLINE)?;
    let before = revision(&client).await?;
    let (account, devices) = roster(&client).await?;
    let owner = hex::encode(Sha256::digest(
        serde_json::to_vec(&(&account, &devices, before)).map_err(|_| CHANGED)?,
    ));
    if roster(&client).await? != (account.clone(), devices.clone()) ||
        before != revision(&client).await? ||
        !client.shares_pinned_provider_generation(&source.pin_provider_generation().await.map_err(|_| CHANGED)?) {
        return Err(CHANGED);
    }
    let rows = devices.iter().map(|d| json!({
        "id":d.id, "name":d.name, "platform":d.platform, "local":d.current,
    })).collect::<Vec<_>>();
    println!("{}",json!({"file_roster":{"owner":owner,"account":account,"devices":rows}}));
    Ok(())
}
#[cfg(target_os = "linux")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileReviewCommand {
    owner: String,
    account: String,
    device: String,
}
#[cfg(target_os = "linux")]
async fn file_review(cmd: FileReviewCommand) -> Result<()> {
    let source = Client::connect("com.centeral.desktop.qt").await.map_err(|_| OFFLINE)?;
    let client = source.pin_provider_generation().await.map_err(|_| OFFLINE)?;
    let before = revision(&client).await?;
    let (account, devices) = roster(&client).await?;
    let owner = hex::encode(Sha256::digest(
        serde_json::to_vec(&(&account, &devices, before)).map_err(|_| CHANGED)?,
    ));
    let peer = devices.iter().find(|d| !d.current && !d.revoked && d.id == cmd.device)
        .ok_or(CHANGED)?;
    if cmd.owner != owner || cmd.account != account ||
        roster(&client).await? != (account.clone(), devices.clone()) ||
        before != revision(&client).await? ||
        !client.shares_pinned_provider_generation(&source.pin_provider_generation().await.map_err(|_| CHANGED)?) {
        return Err(CHANGED);
    }
    let review = centeral::direct_file_sender::file_sender_review(&client, &owner, &account, &peer.id, peer.added_at)
        .await.map_err(|_| "Centeral file-transfer review unavailable. Check the original linked device.")?;
    if roster(&client).await? != (account.clone(), devices.clone()) || before != revision(&client).await? {
        return Err(CHANGED);
    }
    println!("{}", json!({"file_review":{"owner":owner,"account":account,"device":peer.id,"review":review}}));
    Ok(())
}
#[cfg(target_os = "linux")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileStatusCommand {
    owner: String,
    account: String,
    device: String,
    offer_id: String,
}
#[cfg(target_os = "linux")]
async fn file_status(cmd: FileStatusCommand) -> Result<()> {
    let client = Client::connect("com.centeral.desktop.qt").await.map_err(|_| OFFLINE)?
        .pin_provider_generation().await.map_err(|_| OFFLINE)?;
    let before = revision(&client).await?;
    let (account, devices) = roster(&client).await?;
    let owner = hex::encode(Sha256::digest(
        serde_json::to_vec(&(&account, &devices, before)).map_err(|_| CHANGED)?,
    ));
    let peer_added_at = devices.iter().find(|d| !d.current && !d.revoked && d.id == cmd.device)
        .ok_or(CHANGED)?.added_at;
    if cmd.owner != owner || cmd.account != account ||
        roster(&client).await? != (account.clone(), devices) ||
        before != revision(&client).await? { return Err(CHANGED); }
    let receipt = centeral::direct_file_sender::original_status(&client, &account, &cmd.device, peer_added_at, &cmd.offer_id)
        .await.map_err(|_| "The original transfer receipt is unavailable or unresolved.")?;
    println!("{}", json!({"transfer":receipt}));
    Ok(())
}

// Private same-process desktop call; no caller-supplied application identity.
// The Qt caller owns the original cancellation pipe. This duplicate is
// retired with the original request/runtime, including any blocking tasks.
#[cfg(target_os = "linux")]
pub(crate) fn run_ui_request(bytes: &[u8], cancellation: std::os::fd::OwnedFd) -> Vec<u8> {
    let mut original = std::fs::File::from(cancellation);
    let result = match original.read(&mut [0u8; 1]) {
        // EOF (or any cancellation byte) before admission is cancellation,
        // independent of whether Tokio has already delivered FD readiness.
        Ok(_) => Err("Account request interrupted. Refresh before retrying."),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(async {
                    let cancellation = tokio::io::unix::AsyncFd::new(original)
                        .map_err(|_| "Cannot observe account cancellation.")?;
                    tokio::select! {
                        biased;
                        _ = cancellation.readable() => {
                            Err("Account request interrupted. Refresh before retrying.")
                        }
                        outcome = run_ui_command(bytes) => outcome,
                    }
                }),
                Err(_) => Err("Cannot start account request."),
            }
        }
        Err(_) => Err("Cannot observe account cancellation."),
    };
    serde_json::to_vec(&result.unwrap_or_else(|error| json!({"error":error})))
        .unwrap_or_else(|_| b"{\"error\":\"Cannot encode account reply.\"}".to_vec())
}

#[cfg(all(test, target_os = "linux"))]
mod native_ui_request_tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn retired_original_before_admission_is_not_a_command() {
        let (read, write) = UnixStream::pair().unwrap();
        read.set_nonblocking(true).unwrap();
        drop(write);
        let value: Value = serde_json::from_slice(&run_ui_request(b"{}", read.into())).unwrap();
        assert_eq!(value["error"], "Account request interrupted. Refresh before retrying.");
    }

    #[test]
    fn invalid_command_with_live_original_is_rejected() {
        let (read, _write) = UnixStream::pair().unwrap();
        read.set_nonblocking(true).unwrap();
        let value: Value = serde_json::from_slice(&run_ui_request(b"{}", read.into())).unwrap();
        assert_eq!(value["error"], "Invalid account command.");
    }
}

async fn run_ui_command(bytes: &[u8]) -> Result<Value> {
    const LIMIT: usize = 128 * 1024;
    let cmd = (bytes.len() <= LIMIT)
        .then(|| serde_json::from_slice::<Command>(bytes).ok())
        .flatten()
        .ok_or("Invalid account command.")?;
    if matches!(cmd.op, Op::Create | Op::Join) {
        run(cmd).await
    } else {
        tokio::time::timeout(Duration::from_secs(30), run(cmd))
            .await
            .unwrap_or(Err("Provider timed out. Refresh before retrying."))
    }
}

#[tokio::main(flavor = "current_thread")]
pub(crate) async fn run_cli(args: Vec<String>) {
    #[cfg(target_os = "linux")]
    {
        if !args.is_empty() {
            let result = if let [op, raw] = args.as_slice() {
                if op == "send-file" && raw.len() <= 4096 {
                    match serde_json::from_str::<SendFileCommand>(raw) {
                        Ok(cmd) => send_file(cmd).await,
                        Err(_) => Err("Invalid reviewed file command"),
                    }
                } else if op == "file-roster" && raw == "{}" {
                    file_roster().await
                } else if op == "file-review" && raw.len() <= 4096 {
                    match serde_json::from_str::<FileReviewCommand>(raw) {
                        Ok(cmd) => file_review(cmd).await,
                        Err(_) => Err("Invalid file review command"),
                    }
                } else if op == "file-status" && raw.len() <= 4096 {
                    match serde_json::from_str::<FileStatusCommand>(raw) {
                        Ok(cmd) => file_status(cmd).await,
                        Err(_) => Err("Invalid original receipt command"),
                    }
                } else { Err("Invalid account command") }
            } else { Err("Invalid account command") };
            if let Err(error) = result {
                println!("{}", json!({"error": error}));
                std::process::exit(1);
            }
            return;
        }
    }
    const LIMIT: u64 = 128 * 1024;
    let mut bytes = Vec::new();
    let cmd = io::stdin()
        .lock()
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .ok()
        .filter(|len| *len <= LIMIT as usize);
    let result = match cmd {
        Some(_) => run_ui_command(&bytes).await,
        None => Err("Invalid account command."),
    };
    println!("{}", result.unwrap_or_else(|error| json!({"error":error})));
}

#[allow(dead_code)]
fn main() { run_cli(std::env::args().skip(1).collect()); }
