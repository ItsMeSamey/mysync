//! Live end-to-end device pairing test with attached physical Android hardware device.

use centeral::service;
use centeral_sdk::Client;
use centeral_sdk::protocol::{Request, ResourceKind, Response};
use peeroxide::KeyPair;
use std::collections::BTreeMap;
use std::process::Command;
use std::time::Duration;

fn base64_encode(input: &[u8]) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut result = String::new();
    let mut i = 0;
    while i < input.len() {
        let b0 = input[i] as usize;
        let b1 = if i + 1 < input.len() {
            input[i + 1] as usize
        } else {
            0
        };
        let b2 = if i + 2 < input.len() {
            input[i + 2] as usize
        } else {
            0
        };

        let triple = (b0 << 16) | (b1 << 8) | b2;

        result.push(CHARS[(triple >> 18) & 0x3F] as char);
        result.push(CHARS[(triple >> 12) & 0x3F] as char);
        if i + 1 < input.len() {
            result.push(CHARS[(triple >> 6) & 0x3F] as char);
        } else {
            result.push('=');
        }
        if i + 2 < input.len() {
            result.push(CHARS[triple & 0x3F] as char);
        } else {
            result.push('=');
        }
        i += 3;
    }
    result
}

async fn android_request(
    adb_device: &str,
    app_id: &str,
    request: &Request,
) -> Result<Response, String> {
    const RESULT: &str = "/data/user/0/com.smallthingz.centeral/files/debug-command-result.json";
    let adb = "/home/a/.android/sdk/platform-tools/adb";
    let request = serde_json::to_vec(request).map_err(|error| error.to_string())?;
    let request = base64_encode(&request);
    let _ = Command::new(adb)
        .args(["-s", adb_device, "shell", "rm", "-f", RESULT])
        .status()
        .map_err(|error| error.to_string())?;
    let status = Command::new(adb)
        .args([
            "-s",
            adb_device,
            "shell",
            "am",
            "start",
            "-W",
            "-n",
            "com.smallthingz.centeral/.DebugCommandActivity",
            "--es",
            "command",
            "request",
            "--es",
            "app_id",
            app_id,
            "--es",
            "request_base64",
            &request,
        ])
        .status()
        .map_err(|error| error.to_string())?;
    if !status.success() {
        return Err("failed to launch Android debug request".into());
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let output = Command::new(adb)
                .args(["-s", adb_device, "shell", "cat", RESULT])
                .output()
                .map_err(|error| error.to_string())?;
            if output.status.success() {
                let outer: serde_json::Value =
                    serde_json::from_slice(&output.stdout).map_err(|error| error.to_string())?;
                if outer.get("ok").and_then(|value| value.as_bool()) == Some(false) {
                    return Err(outer
                        .get("error")
                        .and_then(|value| value.as_str())
                        .unwrap_or("Android request failed")
                        .to_string());
                }
                if let Some(value) = outer.get("value").and_then(|value| value.as_str()) {
                    return serde_json::from_str(value).map_err(|error| error.to_string());
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .map_err(|_| "Android debug request timed out".to_string())?
}

#[tokio::test]
#[ignore = "requires attached android hardware device via adb and hyperdht"]
async fn live_physical_android_device_pairs_with_host() {
    let adb_device = "MZONCYTO5DW8Y9S8";
    let temp_dir = tempfile::tempdir().unwrap();
    let base = temp_dir.path().to_path_buf();
    let endpoint = temp_dir.path().join("endpoint.json");

    let account_seed: [u8; 32] = rand::random();
    let account = KeyPair::from_seed(account_seed);
    let account_public = account.public_key;
    let swarm = centeral::net::start(account).await.unwrap();

    let _runtime = service::start_with_pairing_identity_at(
        base.clone(),
        Some(swarm),
        Some(hex::encode(account_public)),
        Some(account_seed),
        &endpoint,
    )
    .await
    .unwrap();

    let client = Client::connect_to("com.centeral.live-android-test", &endpoint)
        .await
        .unwrap();

    client
        .register_app("Live Android test", vec![])
        .await
        .unwrap();
    client
        .register_resource(
            "settings",
            "Settings",
            ResourceKind::KeyValue,
            BTreeMap::new(),
        )
        .await
        .unwrap();
    client
        .kv_put("settings", "theme", b"midnight".to_vec())
        .await
        .unwrap();
    client
        .register_resource("files", "Files", ResourceKind::Hyperdrive, BTreeMap::new())
        .await
        .unwrap();
    client
        .file_put("files", "/hello.txt", b"hello from desktop".to_vec())
        .await
        .unwrap();

    let invite = client
        .create_device_invite(Duration::from_secs(900))
        .await
        .unwrap();
    eprintln!("Pairing endpoint hints: {:?}", invite.endpoints);

    let invite_json = serde_json::json!({
        "type": "centeral_device_invite",
        "account_public_key": invite.account_public_key,
        "device_public_key": invite.device_public_key,
        "code": invite.code,
        "endpoints": invite.endpoints,
    })
    .to_string();

    let invite_b64 = base64_encode(invite_json.as_bytes());

    let _ = Command::new("/home/a/.android/sdk/platform-tools/adb")
        .args([
            "-s",
            adb_device,
            "shell",
            "rm",
            "-f",
            "/data/user/0/com.smallthingz.centeral/files/debug-command-result.json",
        ])
        .status();

    // Launch debug activity on physical Android device to join this invite
    let status = Command::new("/home/a/.android/sdk/platform-tools/adb")
        .args([
            "-s",
            adb_device,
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
            &invite_b64,
            "--es",
            "device_name",
            "Redmi_Note_10S",
            "--es",
            "platform",
            "Android",
        ])
        .status()
        .expect("adb command failed");
    assert!(status.success());

    // Wait until host service receives the pending pairing request
    let pairing_request_id = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let snapshot = service::load_ui_snapshot_with_seed(&base, &account_seed);
            if let Some(req) = snapshot.device_pairing_requests.first() {
                return req.id.clone();
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("android device pairing request never arrived on host");

    eprintln!("Received pairing request from Android device: {pairing_request_id}");

    // Approve the Android device on host
    client
        .respond_to_device_pairing(&pairing_request_id, true)
        .await
        .expect("approval failed");

    eprintln!("Approved pairing request on host, waiting for Android device confirmation...");

    // Wait for Android device to finish pairing and write result
    tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let output = Command::new("/home/a/.android/sdk/platform-tools/adb")
                .args([
                    "-s",
                    adb_device,
                    "shell",
                    "cat",
                    "/data/user/0/com.smallthingz.centeral/files/debug-command-result.json",
                ])
                .output()
                .expect("adb cat failed");
            let text = String::from_utf8_lossy(&output.stdout);
            if text.contains("\"ok\":true") && text.contains(&hex::encode(account_public)) {
                eprintln!("Android device successfully joined host account! Output: {text}");
                break;
            }
            if text.contains("\"ok\":false") {
                panic!("Android device join failed: {text}");
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("android device debug result timed out");

    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let host_devices = client.devices().await.unwrap_or_default();
            let android_devices = android_request(
                adb_device,
                "com.centeral.live-android-test",
                &Request::ListDevices,
            )
            .await;
            if host_devices.len() >= 2
                && matches!(android_devices, Ok(Response::Devices(devices)) if devices.len() >= 2)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("linked devices were not visible on both desktop and Android");

    tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            let kv = android_request(
                adb_device,
                "com.centeral.live-android-test",
                &Request::KvGet {
                    resource_id: "settings".into(),
                    key: "theme".into(),
                },
            )
            .await;
            let file = android_request(
                adb_device,
                "com.centeral.live-android-test",
                &Request::FileGet {
                    resource_id: "files".into(),
                    path: "/hello.txt".into(),
                },
            )
            .await;
            if kv == Ok(Response::Value(Some(b"midnight".to_vec())))
                && file == Ok(Response::Value(Some(b"hello from desktop".to_vec())))
            {
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    })
    .await
    .expect("paired Android device never received KV and Hyperdrive data");
}
