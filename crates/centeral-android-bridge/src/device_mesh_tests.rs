//! Owned local task/Provider controls only. No TUN, packet or enrollment success claim.
use super::*;
use std::sync::atomic::AtomicUsize;

fn pending(handle: JoinHandle<Result<Value>>) -> Arc<Pending> {
    Arc::new(Pending {
        sequence: 1,
        action: Command::StopAll,
        job: AsyncMutex::new(Job {
            handle: Some(handle),
            result: None,
        }),
    })
}
#[tokio::test]
async fn timeout_keeps_original_command_and_replays_its_terminal_error() {
    let count = Arc::new(AtomicUsize::new(0));
    let task_count = count.clone();
    let (release, wait) = oneshot::channel();
    let command = pending(tokio::spawn(async move {
        task_count.fetch_add(1, Ordering::SeqCst);
        wait.await.map_err(|_| "release lost".to_string())?;
        Err("actual owned command error".into())
    }));
    assert!(
        tokio::time::timeout(Duration::from_millis(10), command.wait())
            .await
            .is_err()
    );
    assert!(command.job.lock().await.handle.is_some());
    release.send(()).unwrap();
    assert_eq!(
        command.wait().await,
        Err("actual owned command error".into())
    );
    assert_eq!(
        command.wait().await,
        Err("actual owned command error".into())
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert!(command.job.lock().await.handle.is_none());
}
#[tokio::test]
async fn cancelling_a_borrowed_waiter_retains_the_actual_command_join() {
    let (release, wait) = oneshot::channel();
    let (started, ready) = oneshot::channel();
    let command = pending(tokio::spawn(async move {
        started
            .send(())
            .map_err(|_| "start waiter gone".to_string())?;
        wait.await.map_err(|_| "release lost".to_string())?;
        Ok(json!({"actual_owned_task_completed":true}))
    }));
    let borrowed = command.clone();
    let waiter = tokio::spawn(async move { borrowed.wait().await });
    ready.await.unwrap();
    // The command cannot finish until release. Only the borrowed waiter can
    // hold this mutex, so cancellation below is after its JoinHandle was polled.
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if command.job.try_lock().is_err() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());
    assert!(command.job.lock().await.handle.is_some());
    release.send(()).unwrap();
    assert_eq!(
        command.wait().await.unwrap()["actual_owned_task_completed"],
        true
    );
    assert!(command.job.lock().await.handle.is_none());
}

// A real retained Provider makes these command/identity checks meaningful without
// fabricating a DeviceMeshReview or calling an arbitrary controller proxy.
#[test]
#[ignore = "owned local Provider endpoint; explicit runtime selection with kept result directory"]
fn actual_provider_registry_replays_errors_and_rejects_foreign_owner_without_activation() {
    use std::os::unix::fs::DirBuilderExt;
    let root = std::env::temp_dir().join(format!(
        "centeral-mesh-bridge-{}",
        hex::encode(rand::random::<[u8; 16]>())
    ));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .unwrap();
    let mut mobile = super::super::MobileRuntime::new(root.clone()).unwrap();
    // Known synthetic offline device records exercise actual Provider-issued
    // review capabilities and the command ledger. This is not a pairing or
    // transport authentication proof; the separate three-Provider case owns that.
    let seed = [11; 32];
    let account = hex::encode(peeroxide::KeyPair::from_seed(seed).public_key);
    let local = hex::encode([2; 32]);
    let selected = vec![hex::encode([3; 32]), hex::encode([4; 32])];
    let devices = std::iter::once(local.clone())
        .chain(selected.iter().cloned())
        .map(|id| centeral_sdk::protocol::DeviceRecord {
            current: id == local,
            id,
            name: "Owned offline ledger fixture".into(),
            platform: "linux".into(),
            added_at: 1,
            last_seen_at: 1,
            revoked: false,
        })
        .collect();
    let prepared = centeral::service::import_paired_devices(
        &root.join("data"),
        &seed,
        local,
        "Owned ledger fixture".into(),
        "linux".into(),
        devices,
    );
    let provider = prepared.and_then(|()| {
        mobile
            .runtime
            .block_on(centeral::service::start_with_pairing_identity_at(
                root.join("data"),
                None,
                Some(account.clone()),
                Some(seed),
                &mobile.endpoint_path,
            ))
    });
    let started = provider.is_ok();
    let mut exercise = Err("Provider startup did not complete".to_string());
    if let Ok(provider) = provider {
        mobile.provider = Some(provider);
        mobile.provider_account = Some(account.clone());
        mobile.request_shutdown = Some(tokio::sync::watch::channel(false).0);
        exercise = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
            let context = mobile.request_context()?;
            let generation = context.provider_generation.clone();
            let controller = mobile
                .provider
                .as_ref()
                .ok_or("Provider missing")?
                .device_mesh_controller();
            let first = mobile.mesh.open(
                Open {
                    account: account.clone(),
                    provider_generation: generation.clone(),
                },
                context,
                controller,
            )?;
            let binding: Binding =
                serde_json::from_value(first["binding"].clone()).map_err(|_| "binding decode")?;
            let owner = mobile.mesh.lookup(&binding)?;
            let action = Command::Review {
                device: hex::encode([9; 32]),
            };
            let result = owner.wait_dispatch(owner.begin(1, action.clone(), false)?)?;
            if result["ok"] != false {
                return Err("unrelated device was reviewed".into());
            }
            let replay = owner.wait_dispatch(owner.begin(1, action, false)?)?;
            if replay != result {
                return Err("terminal error was not replayed exactly".into());
            }
            if owner.begin(1, Command::StopAll, false).is_ok() {
                return Err("sequence accepted different action".into());
            }
            let mut wrong = binding.clone();
            wrong.provider_generation = hex::encode([7; 32]);
            if mobile.mesh.lookup(&wrong).is_ok() {
                return Err("replacement generation adopted owner".into());
            }
            wrong = binding.clone();
            wrong.owner = hex::encode([8; 16]);
            if mobile.mesh.lookup(&wrong).is_ok() {
                return Err("foreign owner accepted".into());
            }
            owner.request_stop()?;
            if owner
                .begin(
                    2,
                    Command::Review {
                        device: hex::encode([9; 32]),
                    },
                    false,
                )
                .is_ok()
            {
                return Err("stop failed to close new review".into());
            }
            let stopped = owner.wait_dispatch(owner.begin(2, Command::StopAll, false)?)?;
            if stopped["ok"] != true || stopped["value"]["all_device_connections_stopped"] != true {
                return Err("actual core StopAll did not settle".into());
            }
            let context = mobile.request_context()?;
            let controller = mobile
                .provider
                .as_ref()
                .ok_or("Provider missing")?
                .device_mesh_controller();
            let repeated = mobile.mesh.open(
                Open {
                    account: account.clone(),
                    provider_generation: generation,
                },
                context,
                controller,
            )?;
            if repeated["binding"] != first["binding"] || repeated["last_receipt"] != stopped {
                return Err("Open replaced retained owner/receipt".into());
            }
            if root.join("data/device-mesh-v1").exists() {
                return Err("passive/rejected controls created a mesh store".into());
            }
            // StopAll is not a Provider-joined receipt. Only the real runtime
            // closure below can publish the data-only old-owner outcome.
            if packets::closed_receipt(&binding)?.is_some() {
                return Err("StopAll fabricated Provider closure".into());
            }
            mobile.stop_provider()?;
            if mobile.endpoint_path.exists() {
                return Err("old Provider endpoint survived actual close".into());
            }
            let closed =
                packets::closed_receipt(&binding)?.ok_or("actual joined owner receipt missing")?;
            if closed["closed"] != true
                || closed["cleanup_complete"] != true
                || closed["native_ready"] != false
            {
                return Err("actual joined owner receipt changed meaning".into());
            }
            let mut unrelated = binding.clone();
            unrelated.owner = hex::encode([3; 16]);
            if packets::closed_receipt(&unrelated)?.is_some() {
                return Err("closure receipt accepted a foreign owner".into());
            }
            let restarted =
                mobile
                    .runtime
                    .block_on(centeral::service::start_with_pairing_identity_at(
                        root.join("data"),
                        None,
                        Some(account.clone()),
                        Some(seed),
                        &mobile.endpoint_path,
                    ))?;
            mobile.provider = Some(restarted);
            mobile.provider_account = Some(account.clone());
            mobile.request_shutdown = Some(tokio::sync::watch::channel(false).0);
            let context = mobile.request_context()?;
            let new_generation = context.provider_generation.clone();
            if new_generation == binding.provider_generation {
                return Err("restart did not create a fresh Provider generation".into());
            }
            let next = mobile.mesh.open(
                Open {
                    account: account.clone(),
                    provider_generation: new_generation,
                },
                context,
                mobile
                    .provider
                    .as_ref()
                    .ok_or("restarted Provider missing")?
                    .device_mesh_controller(),
            )?;
            let next_binding: Binding = serde_json::from_value(next["binding"].clone())
                .map_err(|_| "new binding decode")?;
            if next_binding.owner == binding.owner
                || mobile.mesh.lookup(&binding).is_ok()
                || packets::closed_receipt(&next_binding)?.is_some()
                || packets::closed_receipt(&binding)? != Some(closed)
            {
                return Err("closed old-owner data was reused as new-owner authority".into());
            }
            let next_owner = mobile.mesh.lookup(&next_binding)?;
            let next_error = next_owner.wait_dispatch(next_owner.begin(
                1,
                Command::Review {
                    device: hex::encode([9; 32]),
                },
                false,
            )?)?;
            if next_error["ok"] != false {
                return Err("new owner broadened unrelated-device admission".into());
            }
            let set_review = next_owner.wait_dispatch(next_owner.begin(
                2,
                Command::ReviewSet {
                    devices: selected.clone(),
                },
                false,
            )?)?;
            if set_review["ok"] != true
                || set_review["value"]["devices"] != json!(selected)
                || set_review["value"]["stops_devices"] != json!([])
            {
                return Err("exact offline set review failed".into());
            }
            let token = set_review["value"]["review"]
                .as_str()
                .ok_or("set token missing")?
                .to_owned();
            let wrong_kind = next_owner.wait_dispatch(next_owner.begin(
                3,
                Command::Confirm {
                    review: token.clone(),
                    device: selected[0].clone(),
                    stops_devices: vec![],
                },
                false,
            )?)?;
            if wrong_kind["ok"] != false {
                return Err("set token accepted scalar confirmation".into());
            }
            let wrong_set = next_owner.wait_dispatch(next_owner.begin(
                4,
                Command::ConfirmSet {
                    review: token.clone(),
                    devices: vec![selected[0].clone()],
                    stops_devices: vec![],
                },
                false,
            )?)?;
            if wrong_set["ok"] != false {
                return Err("set confirmation silently removed a selected peer".into());
            }
            let confirm = Command::ConfirmSet {
                review: token.clone(),
                devices: selected.clone(),
                stops_devices: vec![],
            };
            let first_confirm =
                next_owner.wait_dispatch(next_owner.begin(5, confirm.clone(), false)?)?;
            if first_confirm["ok"] != false {
                return Err("offline set unexpectedly enrolled transport".into());
            }
            if next_owner.wait_dispatch(next_owner.begin(5, confirm.clone(), false)?)?
                != first_confirm
            {
                return Err("set confirmation error did not replay exactly".into());
            }
            let consumed = next_owner.wait_dispatch(next_owner.begin(6, confirm, false)?)?;
            if consumed["ok"] != false {
                return Err("consumed set review allocated replacement work".into());
            }
            let saved = next_owner.wait_dispatch(next_owner.begin(
                7,
                Command::Snapshots {
                    devices: selected.clone(),
                },
                false,
            )?)?;
            let rows = saved["value"]["devices"]
                .as_array()
                .ok_or("set observations absent")?;
            if saved["ok"] != true
                || rows.len() != selected.len()
                || rows.iter().zip(&selected).any(|(row, device)| {
                    row["device"] != json!(device) || row["phase"] != "saved_operation"
                })
            {
                return Err("mismatched request consumed review or batch failed to retain every original intent".into());
            }
            let stopped_set =
                next_owner.wait_dispatch(next_owner.begin(8, Command::StopAll, false)?)?;
            if stopped_set["ok"] != true {
                return Err("original batch cleanup did not finish".into());
            }
            let retired = next_owner.wait_dispatch(next_owner.begin(
                9,
                Command::Snapshots {
                    devices: selected.clone(),
                },
                false,
            )?)?;
            if retired["ok"] != true
                || retired["value"]["devices"]
                    .as_array()
                    .ok_or("retired observations absent")?
                    .iter()
                    .any(|row| row["phase"] != "idle")
            {
                return Err("batch cleanup left original saved operations".into());
            }
            let scalar = next_owner.wait_dispatch(next_owner.begin(
                10,
                Command::Review {
                    device: selected[0].clone(),
                },
                false,
            )?)?;
            if scalar["ok"] != true {
                return Err("scalar review compatibility lost after set cleanup".into());
            }
            let scalar_token = scalar["value"]["review"]
                .as_str()
                .ok_or("scalar token missing")?
                .to_owned();
            let wrong_kind = next_owner.wait_dispatch(next_owner.begin(
                11,
                Command::ConfirmSet {
                    review: scalar_token.clone(),
                    devices: selected,
                    stops_devices: vec![],
                },
                false,
            )?)?;
            if wrong_kind["ok"] != false {
                return Err("scalar token accepted set confirmation".into());
            }
            let cancelled = next_owner.wait_dispatch(next_owner.begin(
                12,
                Command::CancelReview {
                    review: scalar_token,
                },
                false,
            )?)?;
            if cancelled["ok"] != true || cancelled["value"]["review_cancelled"] != true {
                return Err(
                    "mismatched set confirmation consumed the original scalar review".into(),
                );
            }
            let device = hex::encode([3; 32]);
            let before = mobile
                .runtime
                .block_on(next_owner.controller.subnet_setup_snapshot())?;
            let observed = next_owner.wait_dispatch(next_owner.begin(
                13,
                Command::SubnetStatus {
                    device: device.clone(),
                },
                false,
            )?)?;
            if observed["ok"] != true
                || observed["value"]["setup_phase"] != "not_configured"
                || observed["value"]["connection"] != Value::Null
            {
                return Err("passive subnet status opted in or admitted work".into());
            }
            let subnet_review = next_owner.wait_dispatch(next_owner.begin(
                14,
                Command::SubnetReviewSetup {
                    device: device.clone(),
                },
                false,
            )?)?;
            if subnet_review["ok"] != true || subnet_review["value"]["kind"] != "subnet_setup" {
                return Err("owned subnet setup review failed".into());
            }
            let token = subnet_review["value"]["review"]
                .as_str()
                .ok_or("subnet setup token missing")?
                .to_owned();
            let wrong = next_owner.wait_dispatch(next_owner.begin(
                15,
                Command::SubnetConfirmPrefix {
                    review: token.clone(),
                },
                false,
            )?)?;
            if wrong["ok"] != false {
                return Err("setup token granted a subnet prefix".into());
            }
            let collision = next_owner.wait_dispatch(next_owner.begin(
                16,
                Command::Review {
                    device: device.clone(),
                },
                false,
            )?)?;
            if collision["ok"] != false {
                return Err("endpoint review replaced pending subnet review".into());
            }
            let cancel = next_owner.wait_dispatch(next_owner.begin(
                17,
                Command::CancelReview { review: token },
                false,
            )?)?;
            if cancel["ok"] != true
                || mobile
                    .runtime
                    .block_on(next_owner.controller.subnet_setup_snapshot())?
                    .phase
                    != before.phase
            {
                return Err(
                    "subnet review/cancel wrote setup or lost its original capability".into(),
                );
            }
            let unsupported = Command::SubnetReviewConnect {
                device,
                grant_revision: 1,
            };
            let rejected =
                next_owner.wait_dispatch(next_owner.begin(18, unsupported.clone(), false)?)?;
            if rejected["ok"] != false
                || next_owner.wait_dispatch(next_owner.begin(18, unsupported, false)?)? != rejected
            {
                return Err("unapproved subnet started or lost exact error replay".into());
            }
            let absent = next_owner.wait_dispatch(next_owner.begin(
                19,
                Command::SubnetPacketOpen {
                    connection: hex::encode([6; 16]),
                },
                false,
            )?)?;
            if absent["ok"] != false {
                return Err("caller JSON manufactured a Consumer lease".into());
            }
            Ok(())
        })) {
            Ok(result) => result,
            Err(_) => Err("exercise panicked; actual cleanup follows".into()),
        };
    }
    let cleanup = mobile.stop_provider();
    let endpoint_absent = !mobile.endpoint_path.exists();
    let closed = cleanup.is_ok() && endpoint_absent;
    let receipt = json!({"started":started,"exercise":exercise,"cleanup":cleanup,"endpoint_absent":endpoint_absent,"native_started":false});
    let saved = std::fs::write(
        root.join("mesh-bridge-result.json"),
        serde_json::to_vec_pretty(&receipt).unwrap(),
    );
    if !closed {
        std::mem::forget(mobile);
    } else {
        drop(mobile);
    }
    assert!(
        saved.is_ok(),
        "could not retain owned fixture receipt at {}",
        root.display()
    );
    assert!(
        closed,
        "actual Provider cleanup unresolved; retained {}",
        root.display()
    );
    assert_eq!(
        receipt["exercise"],
        json!({"Ok":null}),
        "owned fixture failure retained at {}",
        root.display()
    );
}

#[test]
fn maximum_selected_set_observations_respect_existing_reply_budget_and_fail_explicitly_on_large_errors()
 {
    let devices: Vec<_> = (1u8..=32).map(|byte| hex::encode([byte; 32])).collect();
    let binding = Binding {
        account: hex::encode([50; 32]),
        provider_generation: hex::encode([51; 32]),
        owner: hex::encode([52; 16]),
    };
    // JSON projection only: the real Provider case above exercises the typed
    // snapshot adapter. No authority or public core snapshot is fabricated here.
    let rows = |error_bytes| {
        devices.iter().map(|device| json!({
        "device":device, "phase":"cleanup_pending", "native_ready":false,
        "local_address":"100.64.1.1", "peer_address":"100.65.1.1",
        "error":"x".repeat(error_bytes), "active_devices":devices, "unknown_deliveries":u64::MAX,
    })).collect::<Vec<_>>()
    };
    let active = || devices.iter().cloned().collect();
    // A full set with substantial per-peer detail fits without truncating IDs,
    // errors or count fields. This is a serialization bound, not32 live peers.
    let result = completed_receipt(
        &binding,
        u64::MAX,
        Ok(set_snapshot_rows(rows(1024), active())),
    )
    .unwrap();
    assert_eq!(result["ok"], true);
    assert!(result.to_string().len() <= RECEIPT_LIMIT);
    assert_eq!(result["value"]["observed_active_devices"], json!(devices));
    assert_eq!(result["value"]["observations_atomic"], false);
    let saved = result["value"]["devices"].as_array().unwrap();
    assert_eq!(saved.len(), devices.len());
    for (row, device) in saved.iter().zip(&devices) {
        assert_eq!(row["device"], json!(device));
        assert_eq!(row["error"], "x".repeat(1024));
        assert_eq!(row["unknown_deliveries"], json!(u64::MAX));
    }
    // Errors are not arbitrarily truncated to manufacture successful readiness.
    // The actual receipt formatter returns the existing explicit oversize failure
    // with original binding/sequence; cleanup remains a separate owned operation.
    let large =
        completed_receipt(&binding, 7, Ok(set_snapshot_rows(rows(4096), active()))).unwrap();
    assert_eq!(large["ok"], false);
    assert_eq!(large["native_ready"], false);
    assert!(large.get("value").is_none());
    assert_eq!(large["binding"], serde_json::to_value(&binding).unwrap());
    assert_eq!(large["sequence"], 7);
    assert!(large.to_string().len() <= RECEIPT_LIMIT);
}
