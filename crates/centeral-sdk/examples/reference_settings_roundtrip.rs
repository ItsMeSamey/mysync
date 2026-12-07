//! Private qualification continuation; existing centeral-sdk example dependency graph.
//! ENDPOINT EXPECTED_ACCOUNT NORMAL_HOST HOST_SHA256 NEW_OUTPUT_DIR
//! Provider startup/retirement is owned externally. Never discovers a default endpoint.
#![forbid(unsafe_code)]

#[cfg(unix)]
mod unix {
    use centeral_sdk::protocol::{ResourceKey, ResourceKind, ResourceRegistration};
    use centeral_sdk::sync_point::{SyncPointDescriptor, SyncPointKind};
    use centeral_sdk::{Client, app_unregister::AppRegistrationBinding};
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use std::{
        collections::BTreeMap,
        fs::{self, File, OpenOptions},
        io::{Read, Write},
        os::{
            fd::OwnedFd,
            unix::{
                fs::{DirBuilderExt, OpenOptionsExt},
                net::UnixStream,
            },
        },
        path::{Path, PathBuf},
        process::{Command, Stdio},
        time::{Duration, Instant},
    };

    const APP: &str = "com.smallthingz.centeral.settings-reference";
    const RESOURCE: &str = "extension/reference/settings";
    const EXTENSION: &str = "abcdefghijklmnopabcdefghijklmnop";
    const NOTE: &str = "Owned reference-host roundtrip";
    const LIMIT: usize = 8192;
    type Result<T> = std::result::Result<T, &'static str>;

    fn require(ok: bool, code: &'static str) -> Result<()> {
        if ok { Ok(()) } else { Err(code) }
    }
    fn lower_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }
    fn digest(bytes: &[u8]) -> String {
        lower_hex(&Sha256::digest(bytes))
    }
    fn save(root: &Path, name: &str, value: &Value) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(value).map_err(|_| "receipt_encoding")?;
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(root.join(name))
            .map_err(|_| "receipt_create")?;
        f.write_all(&bytes)
            .and_then(|_| f.sync_all())
            .map_err(|_| "receipt_write")?;
        File::open(root)
            .and_then(|f| f.sync_all())
            .map_err(|_| "receipt_directory_sync")
    }
    fn file_digest(path: &Path) -> Result<String> {
        let mut f = File::open(path).map_err(|_| "host_open")?;
        let mut sha = Sha256::new();
        let mut block = [0; 65536];
        loop {
            let n = f.read(&mut block).map_err(|_| "host_read")?;
            if n == 0 {
                break;
            }
            sha.update(&block[..n]);
        }
        Ok(lower_hex(&sha.finalize()))
    }
    fn snapshot_hash(value: &Value) -> Result<String> {
        Ok(digest(
            &serde_json::to_vec(value).map_err(|_| "snapshot_encoding")?,
        ))
    }
    fn descriptor() -> SyncPointDescriptor {
        SyncPointDescriptor {
            id: RESOURCE.into(),
            display_name: "Extension settings".into(),
            kind: SyncPointKind::Configuration,
            schema_version: 1,
            resources: vec![ResourceKey {
                app_id: APP.into(),
                resource_id: RESOURCE.into(),
            }],
        }
    }
    async fn other_reference_app_resources(client: &Client) -> Result<String> {
        let mut rows = client
            .list_resources()
            .await
            .map_err(|_| "resources_read")?;
        rows.retain(|r| !(r.key.app_id == APP && r.key.resource_id == RESOURCE));
        let mut encoded = rows
            .iter()
            .map(serde_json::to_string)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|_| "resources_encode")?;
        encoded.sort();
        snapshot_hash(&json!(encoded))
    }
    async fn binding(client: &Client, account: &str) -> Result<AppRegistrationBinding> {
        let b = client
            .app_registration_binding()
            .await
            .map_err(|_| "registration_read")?
            .ok_or("registration_missing")?;
        require(
            b.account_public_key == account
                && b.app.id == APP
                && b.app.display_name == "Extension settings example"
                && b.app.protocols.is_empty(),
            "registration_differs",
        )?;
        Ok(b)
    }
    async fn setup(
        client: &Client,
        account: &str,
        root: &Path,
    ) -> Result<(
        AppRegistrationBinding,
        centeral_sdk::protocol::ResourceRecord,
        String,
    )> {
        require(
            client.identity().await.map_err(|_| "identity_read")?.0 == account,
            "account_differs",
        )?;
        let before_other = other_reference_app_resources(client).await?;
        let existing = client
            .app_registration_binding()
            .await
            .map_err(|_| "registration_read")?;
        if existing.is_none() {
            require(
                client
                    .list_resources()
                    .await
                    .map_err(|_| "resources_read")?
                    .is_empty(),
                "unregistered_namespace_has_existing_resources",
            )?;
            // Ordinary explicit registration, not atomic enrollment. This QA owner must keep lifecycle stable.
            save(
                root,
                "register-app-intent.json",
                &json!({"app":APP,"dispatch":"next","retry":false}),
            )?;
            client
                .register_app("Extension settings example", Vec::new())
                .await
                .map_err(|_| "registration_outcome_unconfirmed")?;
            save(
                root,
                "register-app-result.json",
                &json!({"acknowledged":true}),
            )?;
        }
        let original = binding(client, account).await?;
        let mut matches = client
            .list_resources()
            .await
            .map_err(|_| "resources_read")?
            .into_iter()
            .filter(|r| r.key.app_id == APP && r.key.resource_id == RESOURCE);
        let found = matches.next();
        require(matches.next().is_none(), "resource_ambiguous")?;
        let expected = descriptor();
        // Do not reuse even an apparently empty pre-existing resource: its ownership is not ours.
        require(
            found.is_none(),
            "existing_reference_resource_requires_separate_owner_reconciliation",
        )?;
        let record = {
            require(
                binding(client, account).await? == original,
                "registration_changed",
            )?;
            let mut registration = ResourceRegistration {
                id: RESOURCE.into(),
                display_name: "Extension settings".into(),
                kind: ResourceKind::KeyValue,
                metadata: BTreeMap::new(),
            };
            expected
                .attach_to_registration(APP, &mut registration)
                .map_err(|_| "descriptor_invalid")?;
            save(
                root,
                "register-resource-intent.json",
                &json!({"app":APP,"resource":RESOURCE,"dispatch":"next","retry":false}),
            )?;
            let record = client
                .register_resource(
                    registration.id,
                    registration.display_name,
                    registration.kind,
                    registration.metadata,
                )
                .await
                .map_err(|_| "resource_registration_outcome_unconfirmed")?;
            save(
                root,
                "register-resource-result.json",
                &json!({"acknowledged":true,"public_key":record.public_key}),
            )?;
            record
        };
        require(
            record.kind == ResourceKind::KeyValue
                && SyncPointDescriptor::from_resource(&record)
                    .map_err(|_| "descriptor_invalid")?
                    .as_ref()
                    == Some(&expected),
            "resource_differs",
        )?;
        require(
            binding(client, account).await? == original,
            "registration_changed",
        )?;
        let access = client
            .resource_access(RESOURCE, &record.public_key)
            .await
            .map_err(|_| "access_read")?;
        require(
            access.can_read && access.can_write,
            "reference_access_missing",
        )?;
        require(
            other_reference_app_resources(client).await? == before_other,
            "other_reference_app_resources_changed",
        )?;
        save(
            root,
            "setup-verified.json",
            &json!({"account":account,"app":APP,"resource":RESOURCE,"public_key":record.public_key,"other_reference_app_resources_sha256":before_other,"registration_sha256":snapshot_hash(&serde_json::to_value(&original).map_err(|_| "registration_encode")?)?,"ordinary_registration_verified":true,"new_resource_from_absent_preflight":true,"atomic_enrollment":false,"scope":"Externally owned local QA Provider, no sharing/network peer or other selected writer."}),
        )?;
        Ok((original, record, before_other))
    }
    fn read_exact_before(
        stream: &mut UnixStream,
        mut bytes: &mut [u8],
        deadline: Instant,
    ) -> Result<()> {
        while !bytes.is_empty() {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or("host_deadline_outcome_unconfirmed")?;
            stream
                .set_read_timeout(Some(remaining))
                .map_err(|_| "read_timeout_setup")?;
            let n = stream.read(bytes).map_err(|_| "host_reply_unconfirmed")?;
            require(n > 0, "host_reply_eof")?;
            bytes = &mut bytes[n..];
        }
        Ok(())
    }
    fn exchange(
        input: &mut UnixStream,
        output: &mut UnixStream,
        root: &Path,
        id: u64,
        command: Value,
    ) -> Result<Value> {
        save(
            root,
            &format!("message-{id}-intent.json"),
            &json!({"id":id,"op":command["op"],"key":command.get("key"),"command_sha256":snapshot_hash(&command)?,"retry":false}),
        )?;
        let bytes = serde_json::to_vec(&json!({"id":id,"command":command}))
            .map_err(|_| "command_encode")?;
        require(bytes.len() <= LIMIT, "command_limit")?;
        let deadline = Instant::now() + Duration::from_secs(20);
        input
            .set_write_timeout(Some(Duration::from_secs(20)))
            .map_err(|_| "write_timeout_setup")?;
        input
            .write_all(&(bytes.len() as u32).to_ne_bytes())
            .and_then(|_| input.write_all(&bytes))
            .and_then(|_| input.flush())
            .map_err(|_| "host_write_unconfirmed")?;
        let mut header = [0; 4];
        read_exact_before(output, &mut header, deadline)?;
        let n = u32::from_ne_bytes(header) as usize;
        require(n > 0 && n <= LIMIT, "reply_limit")?;
        let mut body = vec![0; n];
        read_exact_before(output, &mut body, deadline)?;
        let reply: Value = serde_json::from_slice(&body).map_err(|_| "invalid_reply")?;
        require(
            reply.get("id").and_then(Value::as_u64) == Some(id)
                && reply.get("ok") == Some(&Value::Bool(true)),
            "host_rejected_or_unconfirmed",
        )?;
        let snapshot = reply.get("snapshot").cloned().ok_or("snapshot_missing")?;
        save(
            root,
            &format!("message-{id}-result.json"),
            &json!({"id":id,"ok":true,"snapshot_sha256":snapshot_hash(&snapshot)?}),
        )?;
        Ok(snapshot)
    }
    fn same_identity(snapshot: &Value, account: &str, resource: &str) -> Result<()> {
        require(
            snapshot.get("account").and_then(Value::as_str) == Some(account)
                && snapshot.get("resource").and_then(Value::as_str) == Some(resource)
                && snapshot.get("writable") == Some(&Value::Bool(true)),
            "snapshot_identity_or_access",
        )
    }
    fn run_host(host: &Path, runtime: &Path, account: &str, key: &str, root: &Path) -> Result<()> {
        let stderr = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(root.join("host.stderr"))
            .map_err(|_| "stderr_create")?;
        let (mut input, child_input) = UnixStream::pair().map_err(|_| "stdin_pair")?;
        let (mut output, child_output) = UnixStream::pair().map_err(|_| "stdout_pair")?;
        // Connected socket pairs are only the child's stdin/stdout, never listening endpoints.
        let mut child = Command::new(host)
            .arg(format!("chrome-extension://{EXTENSION}/"))
            .env("CENTERAL_REFERENCE_EXTENSION_ID", EXTENSION)
            .env("XDG_RUNTIME_DIR", runtime)
            .stdin(Stdio::from(OwnedFd::from(child_input)))
            .stdout(Stdio::from(OwnedFd::from(child_output)))
            .stderr(stderr)
            .spawn()
            .map_err(|_| "host_spawn")?;
        let work = (|| -> Result<()> {
            save(
                root,
                "host-child.json",
                &json!({"pid":child.id(),"owner":"original Child retained until wait","normal_binary":host}),
            )?;
            let original = exchange(
                &mut input,
                &mut output,
                root,
                1,
                json!({"op":"attach","account":account,"expected_resource":key}),
            )?;
            same_identity(&original, account, key)?;
            let cells = original
                .get("cells")
                .and_then(Value::as_object)
                .ok_or("cells_missing")?;
            require(
                cells.len() == 3
                    && cells.contains_key("theme")
                    && cells.contains_key("density")
                    && cells.contains_key("note"),
                "cells_invalid",
            )?;
            require(
                cells.values().all(|cell| *cell == json!({"kind":"absent"})),
                "new_fixture_has_preexisting_cells",
            )?;
            let note = cells["note"].clone();
            // Private recovery evidence, never stdout/stderr. Must survive a later lost write reply.
            save(
                root,
                "original-cells.private.json",
                &json!({"account":account,"resource":key,"cells":cells,"restoration":"Only after known replies; unresolved writes are never automatically replayed."}),
            )?;
            let edited = exchange(
                &mut input,
                &mut output,
                root,
                2,
                json!({"op":"change","key":"note","cell":{"kind":"value","value":NOTE}}),
            )?;
            let reread = exchange(&mut input, &mut output, root, 3, json!({"op":"snapshot"}))?;
            for snapshot in [&edited, &reread] {
                same_identity(snapshot, account, key)?;
                require(
                    snapshot["cells"]["note"] == json!({"kind":"value","value":NOTE})
                        && snapshot["cells"]["theme"] == cells["theme"]
                        && snapshot["cells"]["density"] == cells["density"],
                    "readback_differs",
                )?;
            }
            // Serialized newly-created QA fixture only: known ACK + exact own-value reread precede restore.
            // This is conditional resource identity, not per-key CAS or concurrent-writer acceptance.
            let restored = exchange(
                &mut input,
                &mut output,
                root,
                4,
                json!({"op":"change","key":"note","cell":note}),
            )?;
            let final_read = exchange(&mut input, &mut output, root, 5, json!({"op":"snapshot"}))?;
            for snapshot in [&restored, &final_read] {
                same_identity(snapshot, account, key)?;
                require(
                    snapshot["cells"] == original["cells"],
                    "restoration_differs",
                )?;
            }
            save(
                root,
                "functional-result.json",
                &json!({"attach":true,"change_ack_and_readback":true,"separate_reread":true,"original_cells_restored":true,"local_ack_only":true,"cross_device":false}),
            )?;
            Ok(())
        })();
        drop(input); // Normal EOF first on success and every error; never resend an uncertain request.
        let mut forced = false;
        let mut stop_error = false;
        let deadline = Instant::now() + Duration::from_secs(25);
        let waited = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Ok(None) => {
                    forced = true;
                    stop_error = child.kill().is_err();
                    // Even if signalling raced natural exit or failed, retain and wait the same Child.
                    break child.wait();
                }
                Err(_) => {
                    let _ = save(
                        root,
                        "host-wait-observation.json",
                        &json!({"try_wait_error":true,"pid":child.id(),"owner":"Original Child retained for wait"}),
                    );
                    break child.wait();
                }
            }
        };
        let mut extra = [0u8; 1];
        let eof = output
            .set_read_timeout(Some(Duration::from_secs(2)))
            .is_ok()
            && matches!(output.read(&mut extra), Ok(0));
        save(
            root,
            "host-closure.json",
            &json!({"exit_code":waited.as_ref().ok().and_then(|s|s.code()),"success":waited.as_ref().is_ok_and(|s|s.success()),"wait_error":waited.is_err(),"forced_owned_child_stop":forced,"stop_error":stop_error,"stdout_eof":eof,"work_error":work.as_ref().err().copied(),"restoration_unresolved":work.is_err()}),
        )?;
        let status = waited.map_err(|_| "host_wait_failed_owner_unresolved")?;
        work?;
        require(status.success() && !forced && eof, "host_closure_failed")
    }
    #[tokio::main(flavor = "current_thread")]
    pub(super) async fn main() {
        if let Err(code) = run().await {
            eprintln!("reference-roundtrip: {code}");
            std::process::exit(1);
        }
    }
    async fn run() -> Result<()> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        require(args.len() == 5, "arguments")?;
        let endpoint = PathBuf::from(&args[0]);
        let account = &args[1];
        let host = PathBuf::from(&args[2]);
        let root = PathBuf::from(&args[4]);
        require(
            endpoint.is_absolute() && host.is_absolute() && root.is_absolute(),
            "absolute_paths_required",
        )?;
        require(
            AppRegistrationBinding::valid_account(account),
            "account_invalid",
        )?;
        require(
            endpoint.file_name().is_some_and(|x| x == "endpoint.json")
                && endpoint
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|x| x == "centeral"),
            "owned_endpoint_shape",
        )?;
        let runtime = endpoint
            .parent()
            .and_then(Path::parent)
            .ok_or("runtime_path")?;
        require(file_digest(&host)? == args[3], "host_artifact_mismatch")?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .map_err(|_| "new_output_required")?;
        save(
            &root,
            "intent.json",
            &json!({"account":account,"app":APP,"resource":RESOURCE,"host":host,"host_sha256":args[3],"endpoint_path":endpoint,"provider_start":false,"automatic_retry":false,"external_precondition":"Original QA owner keeps endpoint/account/registration lifecycle stable for setup and child attachment; this helper cannot atomically enroll or compare the two independent clients Provider identities."}),
        )?;
        let result = async {
            let client = Client::connect_to(APP, &endpoint)
                .await
                .map_err(|_| "owned_provider_unavailable")?
                .pin_provider_generation()
                .await
                .map_err(|_| "provider_pin")?;
            let (original, record, others) = setup(&client, account, &root).await?;
            run_host(&host, runtime, account, &record.public_key, &root)?;
            require(
                binding(&client, account).await? == original,
                "registration_changed_after_host",
            )?;
            require(
                other_reference_app_resources(&client).await? == others,
                "other_reference_app_resources_changed_after_host",
            )?;
            let records = client
                .list_resources()
                .await
                .map_err(|_| "resources_read")?;
            require(
                records.iter().any(|r| r == &record),
                "resource_changed_after_host",
            )?;
            Ok(())
        }
        .await;
        save(
            &root,
            "result.json",
            &json!({"passed":result.is_ok(),"error":result.as_ref().err().copied(),"provider_retirement":"external original owner must close and verify endpoint absence","browser_or_extension":false,"replay_permitted":false,"preservation_scope":"Other resources in this reference app plus original target identity/settings; all other apps/profiles remain external owner evidence."}),
        )?;
        result
    }
}

#[cfg(unix)]
fn main() {
    unix::main();
}

#[cfg(not(unix))]
fn main() {
    eprintln!("reference-roundtrip: this QA continuation requires a Unix target");
    std::process::exit(2);
}
