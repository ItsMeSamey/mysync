//! Explicitly scheduled invocation of the documented, unchanged SDK example.
//! The selected executable must have a separately verified producer/source binding.
use centeral_sdk::Client;
use centeral_sdk::protocol::{ResourceKey, ResourceKind};
use centeral_sdk::sync_point::{SyncPointDescriptor, SyncPointKind};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const APP: &str = "owned.example.configuration";
const RESOURCE: &str = "extension/owned-example/settings";
const SETTING: &str = "appearance.theme";

fn save_record(root: &Path, name: &str, record: &serde_json::Value) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join(name))
        .map_err(|error| error.to_string())?;
    file.write_all(&serde_json::to_vec_pretty(record).map_err(|error| error.to_string())?)
        .map_err(|error| error.to_string())?;
    file.sync_all().map_err(|error| error.to_string())?;
    File::open(root)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| error.to_string())?;
    File::open(root.parent().ok_or("fixture has no parent")?)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| error.to_string())
}

fn digest(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|error| error.to_string())?;
    let mut hash = Sha256::new();
    let mut bytes = [0_u8; 16 * 1024];
    loop {
        let count = file.read(&mut bytes).map_err(|error| error.to_string())?;
        if count == 0 {
            break;
        }
        hash.update(&bytes[..count]);
    }
    Ok(hex::encode(hash.finalize()))
}

fn absolute_environment(name: &str) -> Result<PathBuf, String> {
    let value = PathBuf::from(std::env::var_os(name).ok_or_else(|| format!("missing {name}"))?);
    if !value.is_absolute() {
        return Err(format!("{name} must be absolute"));
    }
    Ok(value)
}

async fn observe_child(child: &mut Child) -> Result<std::process::ExitStatus, String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            return Err("example deadline expired; child still retained for cleanup".into());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn inspect_setting(client: &Client) -> Result<serde_json::Value, String> {
    let records = client
        .list_resources()
        .await
        .map_err(|error| error.to_string())?;
    if records.len() != 1 {
        return Err("expected exactly one example resource".into());
    }
    let record = &records[0];
    let expected = SyncPointDescriptor {
        id: RESOURCE.into(),
        display_name: "Extension settings".into(),
        kind: SyncPointKind::Configuration,
        schema_version: 1,
        resources: vec![ResourceKey {
            app_id: APP.into(),
            resource_id: RESOURCE.into(),
        }],
    };
    if record.key != expected.resources[0]
        || record.kind != ResourceKind::KeyValue
        || SyncPointDescriptor::from_resource(record).map_err(|error| error.to_string())?
            != Some(expected)
    {
        return Err("example resource identity or configuration descriptor differs".into());
    }
    let value = client
        .kv_get(RESOURCE, SETTING)
        .await
        .map_err(|error| error.to_string())?;
    if value.as_deref() != Some(b"\"system\"".as_slice()) {
        return Err("independent SDK read did not observe the exact example setting".into());
    }
    Ok(serde_json::json!({"resource": record, "value": "system"}))
}

async fn tombstone_setting(client: &Client) -> Result<serde_json::Value, String> {
    let records = client
        .list_resources()
        .await
        .map_err(|error| error.to_string())?;
    let Some(record) = records
        .iter()
        .find(|record| record.key.app_id == APP && record.key.resource_id == RESOURCE)
    else {
        return Err("example resource absent; no tombstone qualification".into());
    };
    // Delete only this owned synthetic key, even when the preceding invocation failed.
    client
        .kv_delete(RESOURCE, SETTING)
        .await
        .map_err(|error| error.to_string())?;
    if client
        .kv_get(RESOURCE, SETTING)
        .await
        .map_err(|error| error.to_string())?
        .is_some()
    {
        return Err("deleted setting is not absent".into());
    }
    let after = client
        .list_resources()
        .await
        .map_err(|error| error.to_string())?;
    if !after.iter().any(|candidate| candidate == record) {
        return Err("tombstone cleanup changed or removed the resource identity/descriptor".into());
    }
    Ok(
        serde_json::json!({"key": SETTING, "absent": true, "resource_public_key": record.public_key}),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a root-bound extension_settings executable and owned output directory"]
async fn documented_extension_settings_writes_one_setting_and_tombstones_it() -> Result<(), String>
{
    let executable = absolute_environment("CENTERAL_EXTENSION_SETTINGS_EXAMPLE")?;
    let output = absolute_environment("CENTERAL_EXTENSION_SETTINGS_OUTPUT")?;
    let expected_digest =
        std::env::var("CENTERAL_EXTENSION_SETTINGS_SHA256").map_err(|error| error.to_string())?;
    if expected_digest.len() != 64
        || !expected_digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        || digest(&executable)? != expected_digest.to_ascii_lowercase()
    {
        return Err("selected example executable digest differs".into());
    }
    let root = tempfile::Builder::new()
        .prefix("extension-settings-")
        .tempdir_in(output)
        .map_err(|error| error.to_string())?
        .keep();
    // These are deliberately synthetic credentials, derived from a fresh owned fixture path.
    let seed: [u8; 32] = Sha256::digest(root.as_os_str().as_encoded_bytes()).into();
    let account = hex::encode(peeroxide::KeyPair::from_seed(seed).public_key);
    let device = hex::encode(peeroxide::KeyPair::from_seed(Sha256::digest(seed).into()).public_key);
    let runtime_dir = root.join("runtime");
    let endpoint = runtime_dir.join("centeral/endpoint.json");
    let source_digest = hex::encode(Sha256::digest(include_bytes!(
        "../../crates/centeral-sdk/examples/extension_settings.rs"
    )));
    println!("extension_settings owned fixture: {}", root.display());
    save_record(
        &root,
        "intent.json",
        &serde_json::json!({
            "schema": 1, "fixture_root": root, "account_public_key": account,
            "app_id": APP, "resource_id": RESOURCE, "setting": SETTING,
            "planned_endpoint": endpoint, "example": executable,
            "example_sha256": expected_digest, "example_source_sha256": source_digest,
            "artifact_source_applicability": "requires separate root producer binding",
            "network_handle": false, "state": "prepared_before_provider_startup"
        }),
    )?;
    std::fs::create_dir_all(endpoint.parent().ok_or("endpoint has no parent")?)
        .map_err(|error| error.to_string())?;
    let profile = root.join("profile");
    let startup_endpoint = endpoint.clone();
    let startup_account = account.clone();
    // The original startup task is awaited, never aborted or detached on a deadline.
    let startup = tokio::spawn(async move {
        super::start_with_pairing_and_device_identity_at(
            profile,
            None,
            Some(startup_account),
            Some(seed),
            Some(device),
            startup_endpoint,
        )
        .await
    });
    let runtime = startup
        .await
        .map_err(|error| format!("startup join failed: {error}"))??;
    let retirement_id = runtime.retirement_id();
    let stdout_path = root.join("example.stdout");
    let stderr_path = root.join("example.stderr");
    let mut child: Option<Child> = None;
    let mut child_identity = None;
    let mut child_identity_recorded = false;
    let mut pinned: Option<Client> = None;
    let mut child_exit = None;
    let mut forced_child_stop = false;
    let mut observed = None;
    let work = async {
        let client = Client::connect_to(APP, &endpoint)
            .await
            .map_err(|error| error.to_string())?
            .pin_provider_generation()
            .await
            .map_err(|error| error.to_string())?;
        let client = pinned.insert(client);
        if client
            .identity()
            .await
            .map_err(|error| error.to_string())?
            .0
            != account
        {
            return Err("owned Provider account differs".into());
        }
        let stdout = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&stdout_path)
            .map_err(|error| error.to_string())?;
        let stderr = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&stderr_path)
            .map_err(|error| error.to_string())?;
        child = Some(
            Command::new(&executable)
                .args([APP, &account, "owned-example", SETTING, "\"system\""])
                .env("XDG_RUNTIME_DIR", &runtime_dir)
                .stdin(Stdio::null())
                .stdout(stdout)
                .stderr(stderr)
                .spawn()
                .map_err(|error| error.to_string())?,
        );
        child_identity = Some(serde_json::json!({
            "pid": child.as_ref().ok_or("child owner missing")?.id(),
            "owner": "original std::process::Child retained exclusively through reap",
            "fixture_root": root, "example": executable, "example_sha256": expected_digest,
            "argv": [APP, account.as_str(), "owned-example", SETTING, "\"system\""],
            "xdg_runtime_dir": runtime_dir,
            "signal_scope": "only this unreaped Child after try_wait returns None; no PID reconstruction, group or ancestor signal"
        }));
        save_record(
            &root,
            "child-identity.json",
            child_identity.as_ref().ok_or("child identity missing")?,
        )?;
        child_identity_recorded = true;
        let status = observe_child(child.as_mut().ok_or("child owner missing")?).await?;
        child_exit = Some(status.to_string());
        if !status.success() {
            return Err(format!("example exited {status}"));
        }
        let mut stdout = String::new();
        File::open(&stdout_path)
            .map_err(|error| error.to_string())?
            .take(65_537)
            .read_to_string(&mut stdout)
            .map_err(|error| error.to_string())?;
        if stdout.trim() != "Current value: \"system\"" {
            return Err("example stdout did not confirm its actual readback".into());
        }
        observed = Some(inspect_setting(client).await?);
        Ok::<(), String>(())
    };
    let result = {
        let mut timed = Box::pin(tokio::time::timeout(Duration::from_secs(45), work));
        let polled = std::future::poll_fn(|context| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                timed.as_mut().poll(context)
            })) {
                Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
                Ok(std::task::Poll::Ready(result)) => std::task::Poll::Ready(Ok(result)),
                Err(_) => std::task::Poll::Ready(Err(())),
            }
        })
        .await;
        match polled {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                Err("example operation deadline expired; outcome remains unqualified".into())
            }
            Err(()) => {
                Err("example operation panicked; retained owners still require cleanup".into())
            }
        }
    };
    let mut errors: Vec<String> = result.err().into_iter().collect();
    // Termination is only a failure-path action on this exact retained Child.
    if let Some(child) = child.as_mut() {
        match child.try_wait() {
            Ok(Some(_)) => {}
            Ok(None) if child_identity_recorded => {
                forced_child_stop = true;
                if let Err(error) = child.kill() {
                    errors.push(format!("child stop: {error}"));
                }
            }
            Ok(None) => {
                errors.push("child identity record failed; retain original Child for natural exit without signaling".into());
            }
            Err(error) => {
                errors.push(format!("child wait: {error}"));
            }
        }
        // Keep the exact Child until reaped. The outer owned-process runner may
        // bound a stuck cleanup, but this fixture never reports that as closure.
        let mut reported_wait_error = false;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    child_exit = Some(status.to_string());
                    break;
                }
                Ok(None) => {}
                Err(error) if !reported_wait_error => {
                    errors.push(format!("child cleanup wait: {error}"));
                    reported_wait_error = true;
                }
                Err(_) => {}
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    let mut tombstone = None;
    if let Some(client) = pinned.as_ref() {
        match tokio::time::timeout(Duration::from_secs(10), tombstone_setting(client)).await {
            Ok(Ok(receipt)) => {
                tombstone = Some(receipt);
            }
            Ok(Err(error)) => errors.push(error),
            Err(_) => errors.push("tombstone result unknown; do not replay the write".into()),
        }
        match Client::connect_to(APP, &endpoint).await {
            Ok(current) => match current.pin_provider_generation().await {
                Ok(current) if current.shares_pinned_provider_generation(client) => {}
                _ => errors.push("original Provider generation no longer matches".into()),
            },
            Err(error) => errors.push(format!("generation observation: {error}")),
        }
    }
    // Normal shutdown waits for the retained runtime's real retirement barrier.
    runtime.shutdown().await;
    let endpoint_absent = !endpoint.try_exists().map_err(|error| error.to_string())?;
    if !endpoint_absent {
        errors.push("owned endpoint remains after Provider shutdown".into());
    }
    if digest(&executable)? != expected_digest.to_ascii_lowercase() {
        errors.push("selected example executable changed during invocation".into());
    }
    let receipt = serde_json::json!({
        "schema": 1, "fixture_root": root, "example": executable,
        "example_sha256": expected_digest, "example_source_sha256": source_digest,
        "account_public_key": account,
        "provider_retirement_id": retirement_id, "network_handle": false,
        "child_exit": child_exit, "forced_child_stop": forced_child_stop,
        "child_identity": child_identity, "child_identity_recorded": child_identity_recorded,
        "observed": observed, "tombstone": tombstone, "endpoint_absent": endpoint_absent,
        "passed": errors.is_empty(), "errors": errors,
        "scope": "actual documented CLI and independent local SDK checks; no browser, peer replication or throughput claim"
    });
    save_record(&root, "receipt.json", &receipt)?;
    println!(
        "extension_settings receipt: {}",
        root.join("receipt.json").display()
    );
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}
