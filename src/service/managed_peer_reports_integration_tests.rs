// Included in the existing service::tests module to reuse its owned loopback
// peers, normal connection approval, replay pump and joined shutdown.
#[tokio::test(flavor = "current_thread")]
#[ignore = "explicit owned loopback peer-report protocol qualification"]
async fn authenticated_managed_peer_report_delivers_opaque_unavailable_without_an_executor() {
    use futures::FutureExt;
    use std::time::Duration;
    let mut fixture = SharingHistoryPair::new();
    let operation = async {
        fixture.setup_with_seeded_identity(true).await?;
        let owner = fixture.nodes[0].service.clone();
        let requester = fixture.nodes[1].service.clone();
        let group = match owner.handle(SHARING_HISTORY_APP, Request::CreateGroup {
            name: "Owned peer report regression".into(),
        }).await {
            Response::Group(group) => group,
            _ => return Err("owned report group registration failed".to_string()),
        };
        fixture.add_reader(&group.id).await?;
        fixture.fifo_barrier().await?;
        let set_id = "b".repeat(32);
        let mut resources = Vec::new();
        for (role, kind) in [("files", ResourceKind::Hyperdrive),
            ("manifest", ResourceKind::KeyValue), ("entries", ResourceKind::AppendOnlyLog)] {
            let mut registration = resource(&format!("sync/{set_id}/{role}"), kind);
            registration.metadata.insert("centeralsync.set_id".into(), set_id.clone());
            registration.metadata.insert("centeralsync.alpha".into(), "true".into());
            let registered = match owner.handle(SHARING_HISTORY_APP, Request::RegisterResource(registration)).await {
                Response::Resource(resource) => resource,
                _ => return Err("owned report resource registration failed".to_string()),
            };
            sharing_history_applied(&owner, Request::ShareResource {
                group_id: group.id.clone(), resource_id: registered.key.resource_id.clone(),
            }, "share exact owned report role").await?;
            resources.push(registered);
        }
        fixture.fifo_barrier().await?;
        {
            let state = requester.state.lock().await;
            if !resources.iter().all(|resource| state.resources.iter().any(|current| current == resource)) {
                return Err("requester lacks the three exact shared role descriptors".into());
            }
        }
        let before_owner = serde_json::to_value(&*owner.state.lock().await).map_err(|_| "snapshot owner state")?;
        let before_requester = serde_json::to_value(&*requester.state.lock().await).map_err(|_| "snapshot requester state")?;
        let bundle = centeral_sdk::folder_run::FolderRunBundle::from_resources(SHARING_HISTORY_APP, &set_id, &resources)
            .ok_or("exact owned report bundle was rejected")?;
        let peer = fixture.peer(1);
        let expected_account = fixture.account(0);
        let expected_generation = requester.network.as_ref().ok_or("owned requester network absent")?
            .connection_generation(&peer).ok_or("owned report generation absent")?;
        let target = PeerManagedRunTarget { account_public_key: expected_account.clone(),
            device_id: hex::encode(peer), generation: expected_generation };
        let query = requester.peer_managed_run_report(target, bundle.clone());
        tokio::pin!(query);
        let report = loop {
            if let Some(result) = query.as_mut().now_or_never() {
                break result.map_err(|_| "authenticated report request did not receive a reply")?;
            }
            // Existing drive includes a bounded polling wakeup and completes
            // each admitted handler before returning. Do not cancel a handler
            // merely because the query future becomes ready.
            fixture.drive().await?;
        };
        if report.account_public_key != expected_account || report.device_id != hex::encode(peer)
            || report.generation != expected_generation
            || report.bundle != bundle || report.status != PeerManagedRunStatus::Unavailable {
            return Err("reply attribution or opaque missing-executor status differed".into());
        }
        if serde_json::to_value(&*owner.state.lock().await).map_err(|_| "snapshot owner state")? != before_owner
            || serde_json::to_value(&*requester.state.lock().await).map_err(|_| "snapshot requester state")? != before_requester {
            return Err("read-only peer report changed owned durable state".into());
        }
        fixture.check_generations()
    };
    let result = tokio::time::timeout(Duration::from_secs(90), operation).await;
    // Preserve the original result while always joining owned transport and
    // storage cleanup, as in the pre-existing sharing-history tests.
    let cleanup = tokio::time::timeout(Duration::from_secs(30), fixture.shutdown()).await;
    assert!(matches!(cleanup, Ok(Ok(()))), "owned report fixture cleanup: {cleanup:?}; result: {result:?}");
    assert!(matches!(result, Ok(Ok(()))), "owned report protocol result: {result:?}");
}

// The existing runtime pair owns the sole event pumps. The supplied completion
// is a controlled local observation, not an actual filesystem scan/apply result.
#[cfg(all(target_os = "linux", feature = "desktop"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit owned runtime peer-report transport qualification"]
async fn authenticated_managed_peer_report_observes_real_running_and_completed_owner() {
    use centeral_sdk::{
        folder_run::{FolderRunBundle, FolderRunCompletion},
        managed_sync::{
            ManagedFolderDescriptor, ManagedSyncIntent, ManagedSyncMode, ManagedSyncOperationId,
        },
    };
    use futures_util::FutureExt;
    use std::{panic::AssertUnwindSafe, time::{Duration, Instant}};
    const APP: &str = "owned.peer-reports";
    const SET: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    fn check(value: bool, message: &str) -> Result<(), String> {
        if value { Ok(()) } else { Err(message.into()) }
    }
    let mut pair = super::loopback_goodput::OwnedGoodputPair::new().unwrap();
    let root = pair.root().to_owned();
    let report_path = root.join("managed-peer-running-completed-result.json");
    eprintln!("managed_peer_report_fixture={}", root.display());
    std::fs::write(root.join("managed-peer-running-completed-started.json"),
        serde_json::to_vec_pretty(&serde_json::json!({"status":"STARTED_NOT_QUALIFIED",
            "exercise_seconds":120,"cleanup_seconds":60,"retained_fixture":root,"report":report_path}))
            .expect("encode owned peer report start receipt"))
        .expect("retain owned peer report start receipt before startup");
    let mut publisher: Option<ManagedSyncController> = None;
    let mut requester: Option<ManagedSyncController> = None;
    let mut lease: Option<ManagedSyncLease> = None;
    let mut cycle: Option<ManagedSyncCycle> = None;
    let mut receipt: Option<ManagedSyncCycleReceipt> = None;
    // This slot owns the consuming future even when the borrowed exercise wait
    // times out. Dropping it would turn the original cycle into unresolved debt.
    let mut finishing = None;
    let mut finish_result: Option<Result<(), Box<Response>>> = None;
    let mut evidence = serde_json::json!({});
    let exercise = AssertUnwindSafe(tokio::time::timeout(Duration::from_secs(120), async {
        pair.setup_with_runtimes().await?;
        let owner_side = pair.side(0)?;
        let requester_side = pair.side(1)?;
        check(owner_side.account_id != requester_side.account_id
            && owner_side.account_id != owner_side.device_id,
            "fixture requires distinct signed accounts and device transport identity")?;
        let owner_client = pair.client(0, APP).await?;
        let requester_client = pair.client(1, APP).await?;
        for client in [&owner_client, &requester_client] {
            client.register_app("Owned peer reports", Vec::new()).await
                .map_err(|_| "owned report app registration failed")?;
        }
        let group = owner_client.create_group("Owned report reader").await
            .map_err(|_| "owned report group creation failed")?;
        owner_client.add_group_member(&group.id, &requester_side.account_id, GroupRole::Spectator)
            .await.map_err(|_| "owned report reader approval failed")?;
        let mut resources = Vec::new();
        for (role, kind) in [("files", ResourceKind::Hyperdrive),
            ("manifest", ResourceKind::KeyValue), ("entries", ResourceKind::AppendOnlyLog)] {
            let registered = owner_client.register_resource(&format!("sync/{SET}/{role}"), role, kind,
                BTreeMap::from([("centeralsync.set_id".into(), SET.into()),
                    ("centeralsync.alpha".into(), "true".into())])).await
                .map_err(|_| "owned report resource registration failed")?;
            owner_client.share_resource(&group.id, &registered.key.resource_id).await
                .map_err(|_| "owned report resource sharing failed")?;
            resources.push(registered);
        }
        // Only ordinary metadata propagation is awaited. This does not retry a
        // report request or mutate capability/authorization state directly.
        loop {
            let visible = requester_client.list_resources().await
                .map_err(|_| "requester resource observation failed")?;
            if resources.iter().all(|expected| visible.iter().any(|actual| actual == expected)) { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let bundle = FolderRunBundle::from_resources(APP, SET, &resources)
            .ok_or("owned exact bundle was rejected")?;
        let intent = ManagedSyncIntent {
            expected_account: owner_side.account_id.clone(),
            descriptor: ManagedFolderDescriptor::CenteralSyncV1 { set_id: SET.into(), name: "Owned folder".into() },
            expected_bundle: resources, suggested_name: "Owned folder".into(),
        };
        let operation = ManagedSyncOperationId { namespace: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(), sequence: 1 };
        let Response::ManagedFolderSync(pending) = pair.service(0)?.handle(APP,
            Request::RequestManagedFolderSync { operation_id: operation, intent }).await
            else { return Err("ordinary managed request was not admitted".into()); };
        publisher = Some(pair.runtime(0)?.managed_sync_controller());
        requester = Some(pair.runtime(1)?.managed_sync_controller());
        lease = Some(publisher.as_ref().ok_or("publisher controller absent")?.approve(&pending,
            "cccccccccccccccccccccccccccccccc".into(), ManagedSyncMode::SendReceive).await
            .map_err(|_| "ordinary managed request approval failed")?);
        let cycle_started = Instant::now();
        cycle = Some(lease.as_ref().ok_or("original lease absent")?.begin_cycle().await
            .map_err(|_| "original cycle admission failed")?);
        receipt = Some(cycle.as_ref().ok_or("original cycle absent")?.receipt().clone());
        let metrics = requester_client.connection_metrics().await.map_err(|_| "target metrics unavailable")?;
        let exact: Vec<_> = metrics.iter().filter(|metric| metric.account_public_key == owner_side.account_id
            && metric.device_id == owner_side.device_id).collect();
        check(exact.len() == 1, "target transport is absent or ambiguous")?;
        let target = PeerManagedRunTarget { account_public_key: owner_side.account_id.clone(),
            device_id: owner_side.device_id.clone(), generation: exact[0].generation };
        let facade = requester.as_ref().ok_or("requester controller absent")?;
        let mut wrong_account = target.clone();
        wrong_account.account_public_key = requester_side.account_id;
        check(matches!(facade.peer_run_status(wrong_account, bundle.clone()).await,
            Err(PeerManagedRunUnavailable::Unavailable)), "query silently retargeted a different selected account")?;
        let mut wrong_generation = target.clone();
        wrong_generation.generation = target.generation.checked_add(1).ok_or("generation exhausted")?;
        check(matches!(facade.peer_run_status(wrong_generation, bundle.clone()).await,
            Err(PeerManagedRunUnavailable::Unavailable)), "query silently retargeted a replacement generation")?;
        let running = facade.peer_run_status(target.clone(), bundle.clone()).await
            .map_err(|_| "actual Running query failed")?;
        check(running.account_public_key == target.account_public_key && running.device_id == target.device_id
            && running.generation == target.generation && running.bundle == bundle,
            "Running reply attribution changed the selected transport or bundle")?;
        let PeerManagedRunStatus::ReportedRunning { age_at_peer_snapshot: running_age, query_elapsed: running_elapsed }
            = running.status else { return Err("real current cycle was not reported Running".into()); };
        check(running_elapsed == running.received.saturating_duration_since(running.query_started)
            && running_age <= running.received.saturating_duration_since(cycle_started),
            "Running report mixed peer-snapshot age and local query duration")?;
        let completion = FolderRunCompletion { bundle: bundle.clone(), mode: ManagedSyncMode::SendReceive,
            checkpoint: [0x71; 32], logical_entries: 17, uploaded: 5, downloaded: 3,
            deleted_local: 2, deleted_remote: 1, conflicts: 1, preserved_local: 4 };
        let finish_started = Instant::now();
        finishing = Some(Box::pin(cycle.take().ok_or("original cycle already consumed")?
            .finish_with_observation(Ok(()), Some(completion.clone()))));
        finish_result = Some(finishing.as_mut().ok_or("original finish future absent")?.as_mut().await);
        finishing = None;
        check(finish_result.as_ref().is_some_and(Result::is_ok), "original observed finish failed")?;
        let publisher = publisher.as_ref().ok_or("publisher controller absent")?;
        let receipt = receipt.as_ref().ok_or("original cycle receipt absent")?;
        let finished = publisher.completed_cycle(receipt).await.map_err(|_| "exact completion readback failed")?
            .ok_or("exact original completion was not retained")?;
        check(finished.receipt == *receipt && !finished.acknowledged, "completion receipt identity or prior acknowledgment changed")?;
        publisher.acknowledge_cycle_completion(receipt).await.map_err(|_| "exact completion acknowledgment failed")?;
        check(publisher.completed_cycle(receipt).await.map_err(|_| "acknowledgment readback failed")?
            .is_some_and(|finished| finished.receipt == *receipt && finished.acknowledged),
            "original completion acknowledgment was not durable")?;
        let completed = facade.peer_completed_run_report(target.clone(), bundle.clone()).await
            .map_err(|_| "actual Completed query failed")?;
        check(completed.account_public_key == target.account_public_key && completed.device_id == target.device_id
            && completed.generation == target.generation && completed.bundle == bundle,
            "Completed reply attribution changed the selected transport or bundle")?;
        check(completed.completed_view.as_ref() == Some(&centeral_sdk::folder_run::CompletedFolderView::from(&completion)),
            "negotiated checkpoint/mode/schema/logical count did not match real current owner")?;
        let PeerManagedRunStatus::ReportedCompleted { age_at_peer_snapshot: completed_age,
            query_elapsed: completed_elapsed, uploaded, downloaded, deleted_local, deleted_remote, conflicts, preserved_local }
            = completed.status else { return Err("finished original cycle was not reported Completed".into()); };
        check((uploaded, downloaded, deleted_local, deleted_remote, conflicts, preserved_local)
            == (completion.uploaded, completion.downloaded, completion.deleted_local,
                completion.deleted_remote, completion.conflicts, completion.preserved_local),
            "transport changed the exact controlled completion counters")?;
        check(completed_elapsed == completed.received.saturating_duration_since(completed.query_started)
            && completed_age <= completed.received.saturating_duration_since(finish_started),
            "Completed report mixed peer-snapshot age and local query duration")?;
        evidence = serde_json::json!({"target_and_bundle_matched":true,"wrong_account_rejected":true,
            "wrong_generation_rejected":true,"reported_running":true,"reported_completed":true,
            "running_age_at_peer_snapshot_us":running_age.as_micros(),"running_query_elapsed_us":running_elapsed.as_micros(),
            "completed_age_at_peer_snapshot_us":completed_age.as_micros(),"completed_query_elapsed_us":completed_elapsed.as_micros(),
            "counters":{"uploaded":uploaded,"downloaded":downloaded,"deleted_local":deleted_local,
                "deleted_remote":deleted_remote,"conflicts":conflicts,"preserved_local":preserved_local},
            "completion_source":"controlled valid local observation","actual_engine_scan_apply":false,
            "filesystem_convergence":false,"remote_global_durability":false});
        Ok::<(), String>(())
    })).catch_unwind().await;
    let finish_may_have_panicked = exercise.is_err() && finishing.is_some();
    let mut errors = match exercise {
        Ok(Ok(Ok(()))) => Vec::new(),
        Ok(Ok(Err(error))) => vec![error],
        Ok(Err(_)) => vec!["original 120s peer report exercise deadline elapsed".into()],
        Err(_) => vec!["peer report exercise panicked; original owners retained".into()],
    };
    let cleanup = AssertUnwindSafe(tokio::time::timeout(Duration::from_secs(60), async {
        check(!finish_may_have_panicked,
            "original consuming finish may have panicked; do not repoll or acknowledge")?;
        // No data calls or local filesystem worker ran. If the exercise stopped
        // before finishing, close only its original actual cycle without a report.
        if cycle.is_some() {
            check(
                finishing.is_none(),
                "two original finish owners would overlap",
            )?;
            let original = cycle.take().ok_or("original cycle disappeared during cleanup")?;
            finishing = Some(Box::pin(original.finish_with_observation(Ok(()), None)));
        }
        if let Some(original) = finishing.as_mut() {
            finish_result = Some(original.as_mut().await);
            finishing = None;
        }
        if finish_result.as_ref().is_some_and(Result::is_err) {
            errors.push("original cycle finish reported failure".into());
        }
        if let Some(receipt) = &receipt {
            let controller = publisher
                .as_ref()
                .ok_or("original publisher controller absent")?;
            let completed = controller
                .completed_cycle(receipt)
                .await
                .map_err(|_| "cleanup completion readback failed")?
                .ok_or("original completion unresolved; Provider owners retained")?;
            check(
                completed.receipt == *receipt,
                "cleanup observed a different cycle receipt",
            )?;
            if !completed.acknowledged {
                controller
                    .acknowledge_cycle_completion(receipt)
                    .await
                    .map_err(|_| "cleanup exact acknowledgment failed")?;
            }
            check(
                controller
                    .completed_cycle(receipt)
                    .await
                    .map_err(|_| "cleanup acknowledgment readback failed")?
                    .is_some_and(|completed| {
                        completed.receipt == *receipt && completed.acknowledged
                    }),
                "original completion acknowledgment remains unresolved",
            )?;
        }
        lease = None;
        publisher = None;
        requester = None;
        pair.cleanup().await
    })).catch_unwind().await;
    let cleanup_ok = match cleanup {
        Ok(Ok(Ok(()))) => true,
        Ok(Ok(Err(error))) => {
            errors.push(error);
            false
        }
        Ok(Err(_)) => {
            errors
                .push("original 60s peer report cleanup deadline elapsed; owners retained".into());
            false
        }
        Err(_) => { errors.push("original peer report cleanup panicked; owners retained".into()); false }
    };
    let remaining = pair.owned_remaining();
    let pass = errors.is_empty() && cleanup_ok && remaining.is_empty();
    let saved = serde_json::to_vec_pretty(&serde_json::json!({"pass":pass,"evidence":evidence,
        "cleanup_completed":cleanup_ok,"remaining_original_owners":remaining,"errors":errors,
        "exercise_seconds":120,"cleanup_seconds":60,"retained_fixture":root}))
    .map_err(|error| error.to_string())
    .and_then(|bytes| std::fs::write(&report_path, bytes).map_err(|error| error.to_string()));
    if !cleanup_ok {
        std::mem::forget(finishing);
        std::mem::forget(cycle);
        std::mem::forget(lease);
        std::mem::forget(publisher);
        std::mem::forget(requester);
        std::mem::forget(pair);
    }
    assert!(
        pass && saved.is_ok(),
        "owned peer-report fixture: {report_path:?}; receipt {saved:?}"
    );
}
