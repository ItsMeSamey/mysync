//! One bounded actual Controller inspection case beside the retained pair fixture.
//! No Start, upload replay, old-owner reconstruction or historical cleanup occurs.
use super::*;
use crate::service::CenteralService;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "actual retained Shared folders inspection Controller; coordinator dispatch only"]
async fn actual_controller_inspection_preserves_historical_recovery() {
    let mut pair = OwnedGoodputPair::new().unwrap();
    let root = pair.root().to_owned();
    let report = root.join("shared-folders-inspection-result.json");
    let config = root.join("inspection-owner");
    let journal = config.join("shared-folders-requester/operations.json");
    let selected = root.join("selected-recovery-root");
    let wrong = root.join("wrong-selected-root");
    let mut owners: Vec<Arc<Controller>> = Vec::new();
    let mut expected_key = None;
    let mut original_image = None;
    let mut wrong_image = None;
    let mut original_journal = None;
    let mut evidence = json!({});
    save(
        &root.join("shared-folders-inspection-started.json"),
        &json!({
            "status":"STARTED_NOT_QUALIFIED", "exercise_seconds":120, "cleanup_seconds":60,
            "retained_fixture":root, "report":report,
        }),
    )
    .unwrap();
    let exercise = AssertUnwindSafe(tokio::time::timeout(Duration::from_secs(120), async {
        pair.setup_with_runtimes().await?;
        let side = pair.side(0)?;
        let host = pair.client(0, APP).await?;
        host.register_app("Shared folders", vec![PROTOCOL.into(), upload::PROTOCOL.into()])
            .await.map_err(|error| error.to_string())?;
        let resource = host.register_resource("inspection-folder", "Owned recovery folder",
            ResourceKind::Hyperdrive, BTreeMap::new()).await.map_err(|error| error.to_string())?;
        for path in [&config, &selected, &wrong] {
            std::fs::create_dir(path).map_err(|error| error.to_string())?;
        }
        std::fs::write(selected.join("sentinel.txt"), b"preserve selected-root bytes")
            .map_err(|error| error.to_string())?;
        std::fs::write(wrong.join("sentinel.txt"), b"preserve wrong-root bytes")
            .map_err(|error| error.to_string())?;
        let service = pair.service(0)?;
        let (scope, locator) = service.prepare_owned_inspection_stage(&resource, &selected).await?;
        check(scope.account == side.account_id && scope.device == side.device_id,
            "owned legacy fixture does not belong to its selected account/device")?;
        let key = Controller::prepare_owned_inspection_ledger(journal.parent().ok_or("journal parent")?,
            scope, &selected, locator)?;
        expected_key = Some(key.clone());
        original_image = Some(CenteralService::owned_inspection_image(&selected)?);
        wrong_image = Some(CenteralService::owned_inspection_image(&wrong)?);
        original_journal = Some(std::fs::read(&journal).map_err(|error| error.to_string())?);
        let owner = Controller::attach(Context {
            account_id: side.account_id, generation: 1, endpoint: side.endpoint, config_dir: config.clone(),
        }, pair.runtime(0)?);
        owners.push(owner.clone());
        attached(&owner, "inspection", |view| view.refresh_available
            && view.own.iter().any(|row| row.key == key && row.cleanup_pending && !row.stop_available)).await?;
        check(!owner.snapshot().choose_available, "cold recovery unexpectedly allows a new shared root")?;
        let resources_before = serde_json::to_value(host.list_resources().await.map_err(|error| error.to_string())?)
            .map_err(|error| error.to_string())?;
        owner.select_owned_outcomes(vec![
            (true, Ok(Some(selected.clone()))),
            (true, Ok(Some(wrong.clone()))),
            (true, Ok(Some(selected.clone()))),
        ]);
        let mut observations = Vec::new();
        for index in 0..3 {
            dispatch(&owner, ui::Operation::InspectRecovery(key.clone()))?;
            let shown = observed(&owner, |view| matches!(&view.screen, ui::Screen::Review(review)
                if matches!(review.purpose, ui::ReviewPurpose::InspectRecovery { .. })
                    && (review.phase == ui::ExportPhase::Ready || matches!(review.phase, ui::ExportPhase::Failed(_))))).await;
            let ui::Screen::Review(review) = shown.screen else { return Err("inspection review absent".into()); };
            check(review.key == key && !review.start_available && review.cancel_available
                && review.access.is_none() && review.additions.is_none(),
                "read-only inspection exposed mutation or replacement authority")?;
            if index == 1 {
                check(review.local_path == wrong.display().to_string()
                    && matches!(review.phase, ui::ExportPhase::Failed(_))
                    && matches!(review.purpose, ui::ReviewPurpose::InspectRecovery { report: None }),
                    "wrong selected root did not expose an actual read failure without a report")?;
            } else {
                check(review.local_path == selected.display().to_string()
                    && review.phase == ui::ExportPhase::Ready
                    && matches!(review.purpose, ui::ReviewPurpose::InspectRecovery { report: Some(ref report) }
                        if report.saved_operations == 1 && report.unresolved_operations == 1),
                    "actual Controller inspection did not report the retained partial operation")?;
            }
            observations.push(json!({"index":index,"report_visible":index != 1,
                "read_error_visible":index == 1,"start_available":review.start_available}));
            check(original_journal.as_ref() == Some(&std::fs::read(&journal).map_err(|error| error.to_string())?),
                "inspection changed its saved host journal")?;
            check(original_image.as_ref() == Some(&CenteralService::owned_inspection_image(&selected)?)
                && wrong_image.as_ref() == Some(&CenteralService::owned_inspection_image(&wrong)?),
                "inspection changed either selected root")?;
            check(host.folder_exports().await.map_err(|error| error.to_string())?.is_empty(),
                "inspection published a folder export")?;
            if index < 2 {
                dispatch(&owner, ui::Operation::CancelReview { review: review.id, share: key.clone() })?;
                let returned = observed(&owner, |view| matches!(view.screen, ui::Screen::Overview)
                    && view.refresh_available).await;
                check(returned.own.iter().any(|row| row.key == key && row.cleanup_pending && !row.stop_available),
                    "inspection Cancel retired or replaced saved recovery")?;
            }
        }
        check(owner.owned_picker_outcomes_remaining() == 0
            && owner.owned_picker_trace().effect_starts == [0, 3, 0, 0],
            "inspection registered a resource, skipped a real review or started unrelated IO")?;
        check(resources_before == serde_json::to_value(host.list_resources().await.map_err(|error| error.to_string())?)
            .map_err(|error| error.to_string())?, "inspection mutated existing resource registration")?;
        evidence = json!({"observations":observations,"resource_registrations":0,"fresh_reviews":3,
            "no_start":true,"historical_debt_retired":false,
            "native_portal_exercised":false,"registration_race_exercised":false});
        Ok::<(), String>(())
    })).catch_unwind().await;
    let mut errors = match exercise {
        Ok(Ok(Ok(()))) => Vec::new(),
        Ok(Ok(Err(error))) => vec![error],
        Ok(Err(_)) => vec!["original inspection exercise deadline elapsed".into()],
        Err(_) => vec!["inspection exercise panicked; original owners retained".into()],
    };
    for owner in &owners {
        owner.request_stop();
    }
    let mut closures = Vec::new();
    let cleanup = tokio::time::timeout(Duration::from_secs(60), async {
        for owner in &owners {
            loop {
                let closure = owner.join().await;
                if closure.can_release_current_owner() {
                    let expected_error = format!("Historical additions recovery retained at {}", journal.display());
                    if !(expected_key.is_some() && closure.retained_recovery.as_ref() == Some(&journal)
                        && closure.cleanup_pending && !closure.fully_closed()
                        && closure.errors == vec![expected_error]
                        && closure.acknowledged_review_failures.is_empty()) {
                        // Local owners are proven releasable. Keep this semantic
                        // failure, but still perform ordinary Provider cleanup.
                        errors.push("actual inspection close discarded debt or retained an unexpected failure".into());
                    }
                    closures.push(json!({"tasks_joined":closure.tasks_joined,"local_io_joined":closure.local_io_joined,
                        "sessions_settled":closure.sessions_settled,"can_release_current_owner":true,
                        "historical_debt_retired":false,"cleanup_pending":closure.cleanup_pending}));
                    break;
                }
                check(closure.actor_running, "original inspection actor is terminal without release proof")?;
            }
        }
        owners.clear();
        pair.cleanup().await
    }).await;
    let cleanup_ok = match cleanup {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            errors.push(error);
            false
        }
        Err(_) => {
            errors.push("original inspection cleanup deadline elapsed; owners retained".into());
            false
        }
    };
    if let Some(before) = &original_image
        && CenteralService::owned_inspection_image(&selected).as_ref() != Ok(before)
    {
        errors.push("selected root changed after original Close".into());
    }
    if let Some(before) = &wrong_image
        && CenteralService::owned_inspection_image(&wrong).as_ref() != Ok(before)
    {
        errors.push("wrong selected root changed after original Close".into());
    }
    if let Some(before) = &original_journal
        && std::fs::read(&journal).ok().as_ref() != Some(before)
    {
        errors.push("historical journal changed after original Close".into());
    }
    let remaining = pair.owned_remaining();
    let pass = errors.is_empty() && cleanup_ok && remaining.is_empty() && owners.is_empty();
    let saved = save(
        &report,
        &json!({"pass":pass,"evidence":evidence,"controller_closures":closures,
        "cleanup_completed":cleanup_ok,"remaining_original_owners":remaining,"errors":errors,
        "historical_debt_retired":false,"retained_fixture":root}),
    );
    if !cleanup_ok || !owners.is_empty() {
        std::mem::forget(owners);
        std::mem::forget(pair);
    }
    assert!(
        pass && saved.is_ok(),
        "actual inspection fixture: {report:?}; receipt {saved:?}"
    );
}
