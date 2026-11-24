//! Opt-in physical Android/Desktop qualification using a test-owned installation.
//! See docs/physical-android-proof.md. This test never resets Android user data.
#![forbid(unsafe_code)]

use centeral::{net, service};
use centeral_sdk::{
    Client,
    protocol::{Request, ResourceKind, Response},
};
use peeroxide::KeyPair;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    path::{Component, Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::{sleep, timeout};

const APP_ID: &str = "com.centeral.live-android-test";
const PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
const WAIT: Duration = Duration::from_secs(150);

fn local_path(variable: &str) -> PathBuf {
    let path = PathBuf::from(std::env::var(variable).expect(variable));
    assert!(
        !path.is_absolute()
            && path.starts_with(".tmp")
            && !path.components().any(|p| matches!(p, Component::ParentDir)),
        "{variable} must be beneath repository-relative .tmp"
    );
    for ancestor in path.ancestors() {
        assert!(
            !ancestor.is_symlink(),
            "{variable} cannot traverse symlinks"
        );
    }
    path
}

fn private_dir(path: &Path) {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).unwrap();
}

fn private_write(path: &Path, bytes: &[u8]) {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).unwrap();
    file.write_all(bytes).unwrap();
    file.sync_all().unwrap();
}

async fn helper(arguments: Vec<String>) -> Value {
    tokio::task::spawn_blocking(move || {
        let python = std::env::var("CENTERAL_PYTHON").unwrap_or_else(|_| "python3".into());
        assert!(
            !Path::new(&python).is_absolute(),
            "Python must be on PATH or relative"
        );
        // Report this process's actual image, never a caller-selected build artifact.
        // The helper rejects symlinks and checks its receipt/hash at preflight and end.
        let executable = std::env::current_exe().expect("running physical test executable");
        let directory = std::env::current_dir().expect("physical test working directory");
        let executable = executable
            .strip_prefix(&directory)
            .expect("run the staged physical test from its source repository");
        assert!(
            executable.starts_with(".tmp")
                && !executable
                    .components()
                    .any(|part| matches!(part, Component::ParentDir)),
            "running physical test must be staged under repository-relative .tmp"
        );
        let output = Command::new(python)
            .env("CENTERAL_ANDROID_RUNNING_TEST_EXECUTABLE", executable)
            .arg("scripts/android-proof.py")
            .args(arguments)
            .output()
            .expect("launch bounded Android proof helper");
        assert!(
            output.status.success(),
            "Android proof helper failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("structured proof helper result")
    })
    .await
    .expect("Android proof helper worker")
}

fn evidence() -> PathBuf {
    local_path("CENTERAL_ANDROID_EVIDENCE")
}

async fn android(request: Request) -> Response {
    let request_path = evidence().join(format!("request-{:016x}.json", rand::random::<u64>()));
    private_write(&request_path, &serde_json::to_vec(&request).unwrap());
    let value = helper(vec![
        "request".into(),
        request_path.to_string_lossy().into(),
    ])
    .await;
    // Retain response hashes/command completion records, not multi-MiB transport copies.
    fs::remove_file(request_path).unwrap();
    serde_json::from_value(value).expect("current SDK response schema")
}

fn owned_fixture(path: &Path, owner: &str) -> [u8; 32] {
    let state = path.join("fixture.json");
    let record = if state.exists() {
        serde_json::from_slice::<Value>(&fs::read(&state).unwrap()).unwrap()
    } else {
        assert!(
            fs::read_dir(path).unwrap().next().is_none(),
            "refusing to adopt a populated host fixture"
        );
        let record = json!({"owner": owner, "seed": hex::encode(rand::random::<[u8; 32]>())});
        private_write(&state, &serde_json::to_vec(&record).unwrap());
        record
    };
    assert_eq!(
        record["owner"].as_str(),
        Some(owner),
        "host fixture owner mismatch"
    );
    hex::decode(record["seed"].as_str().unwrap())
        .unwrap()
        .try_into()
        .expect("synthetic host seed")
}

fn payload(salt: u64) -> Vec<u8> {
    // Full byte range, differing in every run/direction/cycle; stale data cannot pass.
    let mut state = salt;
    (0..PAYLOAD_BYTES)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

async fn verify_exchange(client: &Client, run: &str, cycle: u32) -> Value {
    let to_android = payload(rand::random::<u64>() | 1);
    let to_desktop = payload(rand::random::<u64>() | 1);
    let desktop_path = format!("/proof-{run}-{cycle}-desktop.bin");
    let android_path = format!("/proof-{run}-{cycle}-android.bin");
    let started = std::time::Instant::now();
    timeout(WAIT, async {
        let (desktop, mobile) = tokio::join!(
            client.file_put("files", &desktop_path, to_android.clone()),
            android(Request::FilePut {
                resource_id: "files".into(),
                path: android_path.clone(),
                bytes: to_desktop.clone(),
            }),
        );
        desktop.expect("desktop FilePut");
        assert_eq!(
            mobile,
            Response::Applied,
            "Android FilePut must be acknowledged"
        );
        loop {
            let host_value = client.file_get("files", &android_path).await.unwrap();
            let phone_value = android(Request::FileGet {
                resource_id: "files".into(),
                path: desktop_path.clone(),
            })
            .await;
            if host_value.as_deref() == Some(to_desktop.as_slice())
                && phone_value == Response::Value(Some(to_android.clone()))
            {
                break;
            }
            sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("bidirectional payload integrity/visibility deadline");
    let record = json!({
        "cycle": cycle, "bytes_each_direction": PAYLOAD_BYTES,
        "desktop_to_android_sha256": hex::encode(Sha256::digest(&to_android)),
        "android_to_desktop_sha256": hex::encode(Sha256::digest(&to_desktop)),
        "exact_bytes_equal": true, "elapsed_seconds": started.elapsed().as_secs_f64(),
    });
    private_write(
        &evidence().join(format!("exchange-{cycle}.json")),
        &serde_json::to_vec_pretty(&record).unwrap(),
    );
    record
}

async fn host(
    seed: [u8; 32],
    fixture: &Path,
) -> (Arc<net::Swarm>, service::ServiceRuntime, Client) {
    let identity = KeyPair::from_seed(seed);
    let public_id = hex::encode(identity.public_key);
    let swarm = timeout(WAIT, net::start(identity)).await.unwrap().unwrap();
    let endpoint = fixture.join("endpoint.json");
    let runtime = timeout(
        WAIT,
        service::start_with_pairing_identity_at(
            fixture.join("provider"),
            Some(swarm.clone()),
            Some(public_id),
            Some(seed),
            &endpoint,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let client = timeout(WAIT, Client::connect_to(APP_ID, &endpoint))
        .await
        .unwrap()
        .unwrap();
    (swarm, runtime, client)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires explicit test-owned Android install, source-qualified APK and public HyperDHT"]
async fn live_physical_android_device_pairs_with_host() {
    assert_eq!(
        std::env::var("CENTERAL_ANDROID_TEST_OWNED").as_deref(),
        Ok("I_OWN_THIS_FRESH_TEST_INSTALL"),
        "never run against unowned/populated Android state"
    );
    let owner = std::env::var("CENTERAL_ANDROID_OWNER").expect("persistent test owner token");
    assert!(owner.len() == 32 && owner.bytes().all(|b| b.is_ascii_hexdigit()));
    let serial = std::env::var("CENTERAL_ANDROID_SERIAL").expect("explicit ADB serial");
    assert!(
        serial
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
    );
    let lock_root = Path::new(".tmp/quality-20261006");
    private_dir(lock_root);
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_root.join(format!("android-{serial}.lock")))
        .unwrap();
    lock.try_lock()
        .expect("another owned Android qualification is running");
    let fixture = local_path("CENTERAL_ANDROID_FIXTURE");
    private_dir(&fixture);
    let seed = owned_fixture(&fixture, &owner);
    let public_id = hex::encode(KeyPair::from_seed(seed).public_key);
    let preflight = helper(vec!["prepare".into(), public_id.clone()]).await;
    let (mut swarm, runtime, client) = host(seed, &fixture).await;
    client
        .register_app("Physical Android proof", vec![])
        .await
        .unwrap();
    client
        .register_resource(
            "files",
            "Physical proof",
            ResourceKind::Hyperdrive,
            BTreeMap::new(),
        )
        .await
        .unwrap();

    if preflight["fresh"] == true {
        let invite = client
            .create_device_invite(Duration::from_secs(600))
            .await
            .unwrap();
        let invite_path = evidence().join("join-command.json");
        let payload = invite.pairing_payload().unwrap();
        // The helper accepts an invite JSON in a private local file and encodes it for Intent.
        let spec = json!({"command": "join-device", "invite": payload,
            "extras": {"device_name": "Centeral-QA", "platform": "Android"}});
        private_write(&invite_path, &serde_json::to_vec(&spec).unwrap());
        let begin = helper(vec!["begin".into(), invite_path.to_string_lossy().into()]).await;
        fs::remove_file(invite_path).unwrap();
        let pairing_id = timeout(WAIT, async {
            loop {
                let snapshot =
                    service::load_ui_snapshot_with_seed(&fixture.join("provider"), &seed).unwrap();
                if let Some(request) = snapshot.device_pairing_requests.first() {
                    break request.id.clone();
                }
                sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("real Android pairing request");
        client
            .respond_to_device_pairing(&pairing_id, true)
            .await
            .unwrap();
        let joined = helper(vec![
            "finish".into(),
            begin["request_id"].as_str().unwrap().into(),
        ])
        .await;
        assert_eq!(joined["public_id"].as_str(), Some(public_id.as_str()));
        assert_eq!(joined["authenticated"], true);
    }

    let android_id = timeout(WAIT, async {
        loop {
            let desktop = client.devices().await.unwrap();
            let mobile = android(Request::ListDevices).await;
            if let Response::Devices(devices) = mobile
                && let Some(phone) = devices.iter().find(|d| d.current && !d.revoked)
                && desktop
                    .iter()
                    .any(|d| d.id == phone.id && !d.current && !d.revoked)
                && devices.iter().any(|d| !d.current && !d.revoked)
            {
                break phone.id.clone();
            }
            sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("same linked device identities on desktop and Android");
    let peer: [u8; 32] = hex::decode(&android_id).unwrap().try_into().unwrap();
    timeout(WAIT, async {
        while !swarm.is_connected(&peer) {
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("physical Android encrypted peer stream");
    // Registration is idempotent and gives the mobile proof client its explicit app identity.
    let registration = Request::RegisterApp(centeral_sdk::protocol::AppRegistration {
        display_name: "Physical Android proof".into(),
        protocols: vec![],
    });
    assert!(matches!(android(registration).await, Response::App(_)));
    timeout(WAIT, async {
        loop {
            if let Response::Resources(resources) = android(Request::ListResources).await
                && resources.iter().any(|resource| {
                    resource.key.app_id == APP_ID && resource.key.resource_id == "files"
                })
            {
                break;
            }
            sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("desktop resource replicated to Android before writes");
    let run = format!(
        "{:x}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let mut exchanges = vec![verify_exchange(&client, &run, 0).await];
    let cycles: u32 = std::env::var("CENTERAL_ANDROID_RECOVERY_CYCLES")
        .unwrap_or_else(|_| "2".into())
        .parse()
        .unwrap();
    assert!((1..=5).contains(&cycles), "recovery cycles must be 1..=5");
    for cycle in 1..=cycles {
        assert!(swarm.disconnect(peer), "close the real owned peer stream");
        assert!(
            !swarm.is_connected(&peer),
            "transport must leave connected admission"
        );
        let started = std::time::Instant::now();
        timeout(WAIT, async {
            while !swarm.is_connected(&peer) {
                sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("automatic physical-peer transport reconnection");
        let record = json!({"cycle": cycle, "admission_closed_observed": true,
            "reconnected": true, "elapsed_seconds": started.elapsed().as_secs_f64()});
        private_write(
            &evidence().join(format!("recovery-{cycle}.json")),
            &serde_json::to_vec_pretty(&record).unwrap(),
        );
        exchanges.push(verify_exchange(&client, &run, cycle).await);
    }
    drop(client);
    // Keep the real Provider consumer alive through ordinary destroy and the
    // connection-child drain. Readiness is not a replacement for the joins below.
    timeout(WAIT, swarm.prepare_qualification_shutdown())
        .await
        .expect("owned network destruction or event drain timed out")
        .expect("ordinary owned network destruction failed");
    timeout(WAIT, runtime.shutdown())
        .await
        .expect("owned provider retirement must actually complete");
    // Retain the original Arc on an ownership failure. Do not clear other
    // owners or manufacture a replacement Swarm to obtain a completion receipt.
    let exclusive = Arc::get_mut(&mut swarm)
        .expect("owned network retains another strong or weak owner after Provider retirement");
    timeout(WAIT, exclusive.join_qualification_shutdown())
        .await
        .expect("original owned network tasks did not join")
        .expect("owned network task or connection child failed");
    drop(swarm);
    helper(vec!["verify".into()]).await;
    let result = json!({"status": "passed", "physical_android": true,
        "account_public_id": public_id, "android_device_id": android_id,
        "source_apk_guard": true, "recovery_cycles": cycles, "exchanges": exchanges,
        "provider_retired": true, "network_tasks_joined": true,
        "scope": "real pairing, bidirectional file replication, encrypted peer-stream close/reconnect; no UI or physical network-handover claim"});
    private_write(
        &evidence().join("runtime-complete.json"),
        &serde_json::to_vec_pretty(&result).unwrap(),
    );
    println!("CENTERAL_ANDROID_PROOF_COMPLETE {}", evidence().display());
    drop(lock);
}
