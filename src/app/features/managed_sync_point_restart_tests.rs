//! One local, no-Swarm integration using the existing real SDK child and actual
//! main executor. Normal Provider replacement is tested; process crash, native
//! picker consent, wall-clock subscription, Android and peer replication are not.
use super::*;

const FIRST: &[u8] = b"advertised application folder before Provider restart";
const SECOND: &[u8] = b"edited while Provider was closed; original application remains exited";

#[derive(Default)]
struct ProviderEpochs {
    current: Option<ServiceRuntime>,
    start_unresolved: bool,
    shutdown_unresolved: bool,
    receipts: Vec<serde_json::Value>,
}
impl ProviderEpochs {
    fn provider(&self) -> Result<&ServiceRuntime, String> {
        self.current
            .as_ref()
            .ok_or_else(|| "owned Provider missing".into())
    }

    async fn open(&mut self, root: &Path) -> Result<(), String> {
        require(
            self.current.is_none() && !self.start_unresolved && !self.shutdown_unresolved,
            "cannot start a replacement before original ownership is settled",
        )?;
        require(
            !root.join("endpoint.json").exists(),
            "old owned endpoint remains",
        )?;
        self.start_unresolved = true;
        let provider = service::start_with_identity_at(
            root.join("provider"),
            None,
            Some(account()),
            &root.join("endpoint.json"),
        )
        .await
        .map_err(error)?;
        // Retain the actual handle immediately after startup returns, before
        // any further await. A failed/unfinished startup is never called closed.
        self.current = Some(provider);
        self.start_unresolved = false;
        Ok(())
    }

    async fn close(&mut self, root: &Path) -> Result<(), String> {
        require(
            !self.shutdown_unresolved && !self.start_unresolved,
            "do not replay an uncertain Provider transition",
        )?;
        self.shutdown_unresolved = true;
        let provider = self.provider()?;
        let retirement = provider.retirement_id();
        let result =
            tokio::time::timeout(Duration::from_secs(20), provider.clone().shutdown()).await;
        let ipc_finished = provider.is_ipc_finished();
        let endpoint_absent = !root.join("endpoint.json").exists();
        self.receipts.push(serde_json::json!({
            "retirement_id":retirement,"shutdown_returned":result.is_ok(),
            "ipc_finished":ipc_finished,"endpoint_absent":endpoint_absent
        }));
        require(
            result.is_ok() && ipc_finished && endpoint_absent,
            "actual Provider retirement did not establish ordinary closure",
        )?;
        self.current.take();
        self.shutdown_unresolved = false;
        Ok(())
    }
}

fn saved_attachment(fixture: &Fixture) -> Result<managed_registry::StoredAttachment, String> {
    let registry = managed_registry::Registry::open(&fixture.root.join("main-config"))?;
    let data = registry.load()?;
    require(
        data.approvals.is_empty() && data.records.len() == 1,
        "expected exactly one settled managed registry attachment",
    )?;
    let record = data
        .records
        .into_iter()
        .next()
        .ok_or("managed record missing")?;
    require(
        record.in_flight.is_none() && record.completed_cycle.is_none(),
        "local managed cycle or acknowledgment remains pending",
    )?;
    Ok(record)
}

async fn fresh_context(
    fixture: &Fixture,
    epochs: &ProviderEpochs,
    runtime: &mut Runtime,
    roots: &KnownNativeRoots,
    generation: u64,
) -> Result<(), String> {
    let endpoint =
        serde_json::from_slice(&std::fs::read(fixture.root.join("endpoint.json")).map_err(error)?)
            .map_err(error)?;
    let context = Context {
        account_id: account(),
        generation,
        endpoint,
        config_dir: fixture.root.join("main-config"),
    };
    let task = set_context(
        runtime,
        Some((context, epochs.provider()?.managed_sync_controller())),
    );
    drain(runtime, task, roots).await?;
    Ok(())
}

async fn observer(fixture: &Fixture) -> Result<Client, String> {
    let client = Client::connect_to(APP, fixture.root.join("endpoint.json"))
        .await
        .map_err(error)?
        .pin_provider_generation()
        .await
        .map_err(error)?;
    require(
        client.identity().await.map_err(error)?.0 == account(),
        "observer account changed",
    )?;
    Ok(client)
}

async fn exercise_restart(
    fixture: &mut Fixture,
    epochs: &mut ProviderEpochs,
    runtime: &mut Runtime,
    roots: &KnownNativeRoots,
    observations: &mut Vec<serde_json::Value>,
) -> Result<(), String> {
    epochs.open(&fixture.root).await?;
    let request = fixture.caller_with_sync_point(true).await?;
    require(
        fixture.child.is_none() && fixture.child_status.is_some_and(|status| status.success()),
        "original SDK caller was not actually reaped with success",
    )?;
    let descriptor = match &request.intent.descriptor {
        ManagedFolderDescriptor::SyncPointV1(descriptor) => descriptor.clone(),
        _ => return Err("caller did not submit the advertised folder descriptor".into()),
    };
    for resource in &request.intent.expected_bundle {
        require(
            SyncPointDescriptor::from_resource(resource)
                .map_err(error)?
                .as_ref()
                == Some(&descriptor),
            "caller returned mismatched advertised bundle metadata",
        )?;
    }
    fresh_context(fixture, epochs, runtime, roots, 1).await?;
    require(
        state(runtime).requests() == [request.clone()],
        "actual main request discovery differs",
    )?;
    let folder = fixture.root.join("managed-folder");
    std::fs::create_dir(&folder).map_err(error)?;
    let proof = RootProof::open_existing(&folder).map_err(error)?;
    dispatch(
        runtime,
        Message::Run(Box::new(Action::Approve(LocalReview {
            request: request.clone(),
            root: proof.snapshot().clone(),
            mode: SyncMode::SendReceive,
            // This child only registered/requested; it never ran a local sync engine,
            // and its actual process already exited before this fixture approval.
            caller_relinquished: true,
        }))),
        roots,
    )
    .await?;
    require(
        row(runtime)?.set.is_some() && !row(runtime)?.needs_review,
        "actual descriptor approval did not finish setup",
    )?;
    std::fs::write(folder.join("after-exit.txt"), FIRST).map_err(error)?;
    require(
        dispatch(runtime, Message::Tick, roots).await? == 1,
        "first actual Tick did not complete exactly one task",
    )?;
    let (first_hash, original_device) = {
        let client = observer(fixture).await?;
        let devices = client.devices().await.map_err(error)?;
        let current = devices
            .iter()
            .filter(|device| device.current)
            .collect::<Vec<_>>();
        require(
            current.len() == 1,
            "owned Provider has no unique current device",
        )?;
        (
            stored_version(&client, FIRST, 1).await?,
            current[0].id.clone(),
        )
    }; // Close the old SDK client before Provider retirement.
    let saved = saved_attachment(fixture)?;
    require(
        request.intent.descriptor.name() != request.app_id
            && saved.view.application_name == request.intent.descriptor.name()
            && row(runtime)?.application_name == saved.view.application_name,
        "approved folder lost its friendly sync-point name in stored or presented state",
    )?;
    require(
        saved.approval.status == ManagedSyncStatus::Approved
            && saved.view.enabled
            && !saved.view.stopped
            && !saved.view.needs_review,
        "first completed attachment is not approved and enabled",
    )?;
    require(
        epochs
            .provider()?
            .managed_sync_controller()
            .recovery_receipt(&saved.approval)
            .await
            .map_err(|_| "native cycle query failed")?
            .is_none(),
        "native cycle remains before restart",
    )?;
    let first_instance = epochs
        .provider()?
        .managed_sync_controller()
        .provider_instance()
        .map_err(|_| "original Provider instance unavailable")?;
    let store = managed_store::store_path(
        &fixture.root.join("main-config"),
        &account(),
        APP,
        &saved.store_id,
    );
    let config_path = store.join("managed-config.json");
    let baseline_path = store.join("state").join(format!("{SET}.json"));
    let config_bytes = std::fs::read(&config_path).map_err(error)?;
    let baseline_bytes = std::fs::read(&baseline_path).map_err(error)?;
    let baseline: centeralsync_core::Manifest =
        serde_json::from_slice(&baseline_bytes).map_err(error)?;
    require(
        baseline
            .entries
            .get("after-exit.txt")
            .is_some_and(|entry| entry.content_hash == first_hash),
        "first managed baseline does not match verified actual bytes",
    )?;
    observations.push(
        serde_json::json!({"phase":"advertised_point_approved_once_and_first_payload_verified",
        "operation":request.operation_id,"attachment_id":saved.approval.attachment_id,
        "store_id":saved.store_id,"provider_instance":first_instance,"payload_sha256":first_hash,
        "baseline_sha256":hex::encode(Sha256::digest(&baseline_bytes))}),
    );

    // Leave the saved approval enabled. This is a normal main/Provider restart,
    // not Pause/Stop followed by a fresh approval or a rewritten stored record.
    require(
        is_quiescent(runtime) && shutdown_error(runtime).is_none(),
        "main owner is not drained",
    )?;
    let task = set_context(runtime, None);
    drain(runtime, task, roots).await?;
    *runtime = Runtime::default();
    epochs.close(&fixture.root).await?;
    std::fs::write(folder.join("after-exit.txt"), SECOND).map_err(error)?;
    require(
        fixture.child.is_none(),
        "caller was relaunched during the offline interval",
    )?;
    epochs.open(&fixture.root).await?;
    let second_instance = epochs
        .provider()?
        .managed_sync_controller()
        .provider_instance()
        .map_err(|_| "replacement Provider instance unavailable")?;
    require(
        second_instance != first_instance,
        "replacement reused original runtime identity",
    )?;
    fresh_context(fixture, epochs, runtime, roots, 2).await?;
    let reopened = saved_attachment(fixture)?;
    require(
        reopened.approval == saved.approval
            && reopened.store_id == saved.store_id
            && reopened.root == saved.root
            && reopened.engine_approval == saved.engine_approval
            && reopened.view.set == saved.view.set
            && reopened.view.application_name == saved.view.application_name
            && row(runtime)?.application_name == saved.view.application_name
            && reopened.view.enabled
            && !reopened.view.needs_review,
        "normal restart replaced approval, store, local binding or saved progress",
    )?;
    require(
        std::fs::read(&config_path).map_err(error)? == config_bytes
            && std::fs::read(&baseline_path).map_err(error)? == baseline_bytes,
        "fresh discovery changed preserved engine config or baseline",
    )?;
    {
        let client = observer(fixture).await?;
        require(
            client
                .managed_folder_sync(request.operation_id.clone())
                .await
                .map_err(error)?
                == Some(saved.approval.clone()),
            "public SDK did not recover the original approved request",
        )?;
        let resources = client.list_resources().await.map_err(error)?;
        require(
            resources.len() == 3
                && request
                    .intent
                    .expected_bundle
                    .iter()
                    .all(|record| resources.contains(record)),
            "restart changed or recreated the exact advertised resource bundle",
        )?;
        let devices = client.devices().await.map_err(error)?;
        require(
            devices.iter().filter(|device| device.current).count() == 1
                && devices
                    .iter()
                    .any(|device| device.current && device.id == original_device),
            "normal restart changed the original current-device identity",
        )?;
        stored_version(&client, FIRST, 1).await?;
    }
    require(
        dispatch(runtime, Message::Tick, roots).await? == 1,
        "replacement main owner did not complete one real synchronization task",
    )?;
    let client = observer(fixture).await?;
    let second_hash = stored_version(&client, SECOND, 2).await?;
    require(
        fixture.child.is_none() && fixture.child_status.is_some_and(|status| status.success()),
        "second payload depended on a live/restarted application caller",
    )?;
    let synced = saved_attachment(fixture)?;
    require(
        synced.approval == saved.approval && synced.store_id == saved.store_id,
        "second sync changed original approval or store identity",
    )?;
    observations.push(
        serde_json::json!({"phase":"same_approved_attachment_synced_after_joined_provider_reopen",
        "provider_instance":second_instance,"payload_sha256":second_hash,"entry_log_count":2,
        "reapproval":false,"request_replayed":false,"caller_restarted":false}),
    );
    let current = row(runtime)?;
    dispatch(
        runtime,
        Message::Run(Box::new(Action::Pause(current))),
        roots,
    )
    .await?;
    require(
        !row(runtime)?.enabled && !row(runtime)?.stopped,
        "normal Pause did not complete",
    )?;
    let current = row(runtime)?;
    dispatch(
        runtime,
        Message::Run(Box::new(Action::Stop(current))),
        roots,
    )
    .await?;
    let terminal = client
        .managed_folder_sync(request.operation_id.clone())
        .await
        .map_err(error)?
        .ok_or("terminal request receipt missing")?;
    require(
        terminal.status == ManagedSyncStatus::Stopped && row(runtime)?.stopped,
        "normal Stop lacks the actual terminal receipt",
    )?;
    require(
        epochs
            .provider()?
            .managed_sync_controller()
            .recovery_receipt(&terminal)
            .await
            .map_err(|_| "final native cycle query failed")?
            .is_none(),
        "native cycle remains after Stop",
    )?;
    require(
        saved_attachment(fixture)?.view.stopped,
        "durable main attachment did not stop",
    )?;
    require(
        std::fs::read(folder.join("after-exit.txt")).map_err(error)? == SECOND,
        "Pause/Stop changed the local file",
    )?;
    let retained_resources = client.list_resources().await.map_err(error)?;
    require(
        retained_resources.len() == 3
            && request
                .intent
                .expected_bundle
                .iter()
                .all(|resource| retained_resources.contains(resource)),
        "Pause/Stop changed the application resource bundle",
    )?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn main_managed_sync_point_survives_joined_provider_restart() {
    let mut fixture = Fixture::new();
    fixture.preservation_reason = "advertised managed restart evidence";
    eprintln!("owned managed restart fixture: {}", fixture.root.display());
    let native = fixture.root.join("native-folder");
    std::fs::create_dir(&native).unwrap();
    let native_saved = fixture.root.join("unrelated-native-config.json");
    let untouched = b"owned unrelated native config remains unchanged across two Provider epochs\n";
    std::fs::write(&native_saved, untouched).unwrap();
    let roots = KnownNativeRoots::Available(vec![native]);
    let mut epochs = ProviderEpochs::default();
    let mut runtime = Runtime::default();
    let mut observations = Vec::new();
    let outcome = AssertUnwindSafe(exercise_restart(
        &mut fixture,
        &mut epochs,
        &mut runtime,
        &roots,
        &mut observations,
    ))
    .catch_unwind()
    .await;
    let mut cleanup_errors = Vec::new();
    if epochs.start_unresolved || epochs.shutdown_unresolved {
        cleanup_errors.push(
            "a Provider transition remains unresolved; no replay or replacement attempted"
                .to_owned(),
        );
    } else if epochs.current.is_some() && is_quiescent(&runtime) {
        for attachment in state(&runtime).attachments().to_vec() {
            if !attachment.stopped
                && let Err(error) = dispatch(
                    &mut runtime,
                    Message::Run(Box::new(Action::Stop(attachment))),
                    &roots,
                )
                .await
            {
                cleanup_errors.push(error);
            }
        }
    }
    let main_closed = is_quiescent(&runtime) && shutdown_error(&runtime).is_none();
    if main_closed {
        let task = set_context(&mut runtime, None);
        if let Err(error) = drain(&mut runtime, task, &roots).await {
            cleanup_errors.push(error);
        }
    } else {
        cleanup_errors.push("actual main work is not quiescent".into());
    }
    drop(runtime);
    if cleanup_errors.is_empty()
        && epochs.current.is_some()
        && let Err(error) = epochs.close(&fixture.root).await
    {
        cleanup_errors.push(error);
    }
    let native_unchanged =
        std::fs::read(&native_saved).ok().as_deref() == Some(untouched.as_slice());
    let clean = cleanup_errors.is_empty()
        && epochs.current.is_none()
        && !epochs.start_unresolved
        && !epochs.shutdown_unresolved
        && main_closed
        && fixture.child.is_none()
        && fixture.child_status.is_some_and(|status| status.success())
        && !fixture.root.join("endpoint.json").exists();
    let exercise_error = match &outcome {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(error.clone()),
        Err(_) => Some("exercise panic; original panic resumed after preserving evidence".into()),
    };
    let saved = create_json(
        &fixture.root.join("managed-restart-result.json"),
        &serde_json::json!({
            "test":"main_managed_sync_point_survives_joined_provider_restart",
            "passed":clean && native_unchanged && exercise_error.is_none(),"exercise_error":exercise_error,
            "observations":observations,"provider_closure":epochs.receipts,"cleanup_errors":cleanup_errors,
            "provider_start_unresolved":epochs.start_unresolved,"provider_shutdown_unresolved":epochs.shutdown_unresolved,
            "provider_handle_retained":epochs.current.is_some(),"main_closed":main_closed,
            "child_reaped":fixture.child.is_none() && fixture.child_status.is_some(),
            "native_config_unchanged":native_unchanged,
            "scope":"actual advertised SDK folder request, real caller exit, trusted main approval once, real executor/core/backend bytes across orderly Provider restart",
            "manual_tick":true,"native_picker_or_timer_acceptance":false,"cross_peer_or_android_acceptance":false
        }),
    );
    assert!(saved.is_ok(), "could not retain restart receipt: {saved:?}");
    assert!(
        clean && native_unchanged,
        "managed restart closure/preservation incomplete; retained {}",
        fixture.root.display()
    );
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(error)) => panic!("managed sync point restart failed: {error}"),
        Err(panic) => std::panic::resume_unwind(panic),
    }
    // Keep this single synthetic fixture on success too, so the child request,
    // actual waits, both Provider closure receipts and bytes can be audited.
}
