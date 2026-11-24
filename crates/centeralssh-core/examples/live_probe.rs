//! Small manual probe for live CenteralSSH integration testing.

use base64::Engine as _;
use centeral_sdk::Client;
use centeralssh_core::SshEngine;
use peeroxide::KeyPair;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let command = args.next().ok_or("missing command")?;
    let root = PathBuf::from(args.next().ok_or("missing config directory")?);
    match command.as_str() {
        "serve-seed" => {
            let seed: [u8; 32] = hex::decode(args.next().ok_or("missing seed")?)?
                .try_into()
                .map_err(|_| "invalid seed")?;
            let remote: [u8; 32] = hex::decode(args.next().ok_or("missing remote device")?)?
                .try_into()
                .map_err(|_| "invalid remote device")?;
            let account = KeyPair::from_seed(seed);
            let account_public = account.public_key;
            let network = centeral::net::start(account).await?;
            let retry_network = network.clone();
            let runtime = centeral::service::start_with_pairing_identity_at(
                root,
                Some(network),
                Some(hex::encode(account_public)),
                Some(seed),
                centeral_sdk::default_endpoint_path(),
            )
            .await?;
            println!("READY\t{}", runtime.port());
            tokio::spawn(async move {
                loop {
                    if !retry_network.connected_keys().contains(&remote) {
                        let _ = retry_network.connect_peer(remote).await;
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            });
            std::future::pending::<()>().await;
        }
        "pair-serve" => {
            let account_seed: [u8; 32] = rand::random();
            let account = KeyPair::from_seed(account_seed);
            let account_public = account.public_key;
            let network = centeral::net::start(account).await?;
            let retry_network = network.clone();
            let runtime = centeral::service::start_with_pairing_identity_at(
                root.clone(),
                Some(network),
                Some(hex::encode(account_public)),
                Some(account_seed),
                centeral_sdk::default_endpoint_path(),
            )
            .await?;
            let client = Client::connect("com.smallthingz.centeralssh.pairing").await?;
            client.register_app("CenteralSSH pairing", vec![]).await?;
            let invite = client
                .create_device_invite(Duration::from_secs(900))
                .await?;
            let payload = serde_json::json!({
                "type": "centeral_device_invite",
                "account_public_key": invite.account_public_key,
                "device_public_key": invite.device_public_key,
                "code": invite.code,
                "expires_at": invite.expires_at,
                "endpoints": invite.endpoints,
            })
            .to_string();
            let payload = base64::engine::general_purpose::STANDARD.encode(payload);
            adb(&["shell", "am", "force-stop", "com.smallthingz.centeral"])?;
            adb(&[
                "shell",
                "am",
                "start",
                "-W",
                "-n",
                "com.smallthingz.centeral/.DebugCommandActivity",
                "--es",
                "command",
                "join-device",
                "--es",
                "invite_base64",
                &payload,
                "--es",
                "device_name",
                "CenteralSSH Android E2E",
                "--es",
                "platform",
                "Android",
            ])?;
            let request_id = tokio::time::timeout(Duration::from_secs(90), async {
                loop {
                    let snapshot =
                        centeral::service::load_ui_snapshot_with_seed(&root, &account_seed)?;
                    if let Some(request) = snapshot.device_pairing_requests.first() {
                        break Ok::<String, String>(request.id.clone());
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            })
            .await??;
            client.respond_to_device_pairing(&request_id, true).await?;
            let remote_device: [u8; 32] = hex::decode(&request_id)?
                .try_into()
                .map_err(|_| "invalid device id")?;
            tokio::time::timeout(Duration::from_secs(120), async {
                loop {
                    let output = Command::new("adb")
                        .args([
                            "shell",
                            "run-as",
                            "com.smallthingz.centeral",
                            "cat",
                            "files/debug-command-result.json",
                        ])
                        .output();
                    if let Ok(output) = output {
                        let value = String::from_utf8_lossy(&output.stdout);
                        if value.contains("\"ok\":true") {
                            break;
                        }
                        if value.contains("\"ok\":false") {
                            return Err(value.into_owned());
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                Ok::<(), String>(())
            })
            .await??;
            println!("READY\t{}\t{}", hex::encode(account_public), runtime.port());
            tokio::spawn(async move {
                loop {
                    if !retry_network.connected_keys().contains(&remote_device) {
                        let _ = retry_network.connect_peer(remote_device).await;
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            });
            std::future::pending::<()>().await;
        }
        "serve" => {
            let keypair = centeral::account::load_keypair()?.ok_or("Centeral account not found")?;
            let network = centeral::net::start(keypair).await?;
            let _runtime = centeral::service::start(root, Some(network)).await?;
            std::future::pending::<()>().await;
        }
        "publish" => {
            let name = args.next().ok_or("missing name")?;
            let host = args.next().ok_or("missing host")?;
            let port = args.next().ok_or("missing port")?.parse()?;
            let mut engine = open_engine(root)?;
            let service = engine.add_service(name, host, port, vec![]).await?;
            engine.publish_all().await?;
            println!("{}", service.id);
        }
        "discover" => {
            let engine = open_engine(root)?;
            for host in engine.discover().await? {
                println!(
                    "{}\t{}\t{}\t{}",
                    host.service_id, host.name, host.device_id, host.device_name
                );
            }
        }
        "forward" => {
            let service_id = args.next().ok_or("missing service id")?;
            let engine = open_engine(root)?;
            let host = engine
                .discover()
                .await?
                .into_iter()
                .find(|host| host.service_id == service_id)
                .ok_or("service not discovered")?;
            let forward = engine.connect(&host).await?;
            // The owner must outlive the caller's use of the printed local socket.
            let wait = async {
                let record = forward.record();
                let mut output = std::io::stdout();
                writeln!(output, "{}\t{}\t{}", record.host, record.port, record.id)?;
                output.flush()?;
                tokio::signal::ctrl_c().await
            }
            .await;
            tokio::time::timeout(Duration::from_secs(20), forward.close())
                .await
                .map_err(|_| "Forward closed locally; remote cleanup is not yet confirmed")??;
            wait?;
        }
        _ => return Err(format!("unknown command: {command}").into()),
    }
    Ok(())
}

fn adb(args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
    let status = Command::new("adb").args(args).status()?;
    if !status.success() {
        return Err(format!("adb command failed with {status}").into());
    }
    Ok(())
}

fn open_engine(root: PathBuf) -> centeralssh_core::Result<SshEngine> {
    match std::env::var_os("CENTERALSSH_ENDPOINT") {
        Some(endpoint) => SshEngine::open_with_endpoint(root, endpoint.into()),
        None => SshEngine::open(root),
    }
}
