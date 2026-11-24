//! Deterministic ordinary registration race against the retained session worker.
use super::*;

fn competing_registration(expected: &AppRecord) -> AppRecord {
    let mut changed = expected.clone();
    changed.display_name.push_str(" concurrent fixture update");
    changed
}
async fn register(service: &CenteralService, app: &AppRecord) -> Result<()> {
    let response = service
        .handle(
            &app.id,
            Request::RegisterApp(AppRegistration {
                display_name: app.display_name.clone(),
                protocols: app.protocols.clone(),
            }),
        )
        .await;
    require(
        response == Response::App(app.clone()),
        "ordinary fixture registration did not apply exactly",
    )
}
async fn restore_fixture_registration(pair: &OwnedMeshPair) -> Result<()> {
    let Ok(controller) = pair.controller(0) else {
        return Ok(());
    };
    let service = pair.service(0)?;
    let expected = controller.subnet_packet_registration();
    let changed = competing_registration(&expected);
    let current = service
        .state
        .lock()
        .await
        .apps
        .iter()
        .find(|app| app.id == expected.id)
        .cloned();
    if current.as_ref() == Some(&changed) {
        register(&service, &expected).await?;
    } else if current.as_ref().is_some_and(|app| app != &expected) {
        return Err("Fixture registration has unrelated contents; not restoring it".into());
    }
    Ok(())
}
async fn join_competing(task: &mut Option<tokio::task::JoinHandle<Result<()>>>) -> Result<()> {
    let Some(original) = task.as_mut() else {
        return Ok(());
    };
    let result = original
        .await
        .map_err(|error| format!("Original registration fixture task failed: {error}"));
    task.take();
    result?
}
async fn exercise_registration_race(
    pair: &mut OwnedMeshPair,
    competing_owner: &mut Option<tokio::task::JoinHandle<Result<()>>>,
) -> Result<()> {
    let SessionFixture {
        c, cs, rid, grant, ..
    } = prepare_session_fixture(pair).await?;
    let review = c.review_subnet_connection(&rid, grant).await?;
    require(
        review.description().creates_packet_registration,
        "fixture packet registration was not absent",
    )?;
    let expected = c.subnet_packet_registration();
    let changed = competing_registration(&expected);
    let gate = cs.controlled.registration_gate.lock().await;
    // Poll the real ordinary SDK mutation to its held registration gate first.
    // Tokio's FIFO mutex then puts the worker behind this exact changed record.
    let competing_service = cs.clone();
    let competing_app = changed.clone();
    let mut competing = Box::pin(async move { register(&competing_service, &competing_app).await });
    require(
        tokio::time::timeout(Duration::from_millis(20), &mut competing)
            .await
            .is_err(),
        "ordinary registration bypassed the held gate",
    )?;
    // Move the same already-polled future into retained ownership. Any outer
    // assertion/timeout leaves this exact entered request joinable by cleanup.
    *competing_owner = Some(tokio::spawn(competing));
    let original = c.confirm_subnet_connection(review.clone()).await?;
    let operation = original.operation();
    tokio::time::timeout(
        Duration::from_secs(2),
        original.original.wait_registration_attempt(),
    )
    .await
    .map_err(|_| "original worker did not reach the held registration gate")?;
    {
        let state = cs.state.lock().await;
        require(
            state.apps.iter().all(|app| app.id != expected.id),
            "registration changed while gate was held",
        )?;
        require(
            state
                .sessions
                .iter()
                .all(|session| session.owner_app != expected.id),
            "session opened before registration commit",
        )?;
    }
    drop(gate);
    // This entered ordinary mutation is awaited to completion, not discarded by
    // an assertion or a new deadline after the commit is allowed to proceed.
    join_competing(competing_owner).await?;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let snapshot = original.snapshot()?;
            if snapshot.operation_error.is_some() {
                return Ok::<_, String>(());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| "worker did not reject the changed registration")??;
    let rejected = tokio::time::timeout(Duration::from_secs(10), original.join())
        .await
        .map_err(|_| "rejected original worker join deadline")??;
    require(
        rejected.operation == operation
            && rejected.operation_error.is_some()
            && !rejected.whole_joined
            && rejected.cleanup_error.is_some(),
        "changed registration did not retain explicit original failure and cleanup debt",
    )?;
    let snapshot = original.snapshot()?;
    require(
        snapshot.session.is_none() && snapshot.native.is_none(),
        "rejected registration created session/native ownership",
    )?;
    {
        let state = cs.state.lock().await;
        require(
            state.apps.iter().find(|app| app.id == changed.id) == Some(&changed),
            "worker overwrote concurrent same-ID registration",
        )?;
        require(
            state
                .sessions
                .iter()
                .all(|session| session.owner_app != expected.id),
            "worker opened a session after changed registration",
        )?;
        let owner = cs
            .mesh
            .caller_owner()?
            .ok_or("original fixture owner absent")?;
        let journal = owner
            .subnet_sessions_locked(&cs, &state, false)?
            .ok_or("original journal absent")?;
        let intent = journal
            .records()
            .find(|intent| intent.operation == operation)
            .ok_or("original intent absent")?;
        require(
            !intent.entered
                && intent.session.is_none()
                && !intent.native_entered
                && !intent.terminal,
            "rejected registration advanced session/native intent",
        )?;
    }
    // Only after the preservation assertions, restore this fixture's exact app
    // through its normal SDK path so the retained original cleanup can complete.
    restore_fixture_registration(pair).await?;
    let closed = tokio::time::timeout(Duration::from_secs(10), original.join())
        .await
        .map_err(|_| "restored original cleanup deadline")??;
    require(
        closed.whole_joined
            && closed.cleanup_error.is_none()
            && closed.operation == operation
            && closed.operation_error == rejected.operation_error,
        "restored fixture cleanup lost the original failure or remained unjoined",
    )?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "owned real Provider/session fixture"]
async fn intervening_same_id_registration_is_preserved_without_session_or_native_entry() {
    let mut pair = OwnedMeshPair::new().expect("owned registration fixture");
    let mut competing_owner = None;
    let root = pair.pair().root().to_path_buf();
    let exercise = {
        let future = exercise_registration_race(&mut pair, &mut competing_owner);
        tokio::pin!(future);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                future.as_mut().poll(cx)
            })) {
                Ok(value) => value,
                Err(_) => std::task::Poll::Ready(Err(
                    "registration fixture panicked; owners retained".into(),
                )),
            }
        });
        tokio::time::timeout(Duration::from_secs(90), guarded).await
    };
    let cleanup = tokio::time::timeout(Duration::from_secs(60), async {
        let competing = join_competing(&mut competing_owner).await;
        let restored = restore_fixture_registration(&pair).await;
        let first = pair.controller(0);
        let second = pair.controller(1);
        let (first, second) = tokio::join!(
            async {
                match first {
                    Ok(owner) => owner.stop().await,
                    Err(error) => Err(error),
                }
            },
            async {
                match second {
                    Ok(owner) => owner.stop().await,
                    Err(error) => Err(error),
                }
            },
        );
        let fixture = pair.cleanup().await;
        let errors: Vec<_> = [competing, restored, first, second, fixture]
            .into_iter()
            .filter_map(Result::err)
            .collect();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    })
    .await;
    let mut remaining = pair.owned_remaining();
    if let Some(task) = &competing_owner {
        remaining.push(format!("original-registration-task:{}:unjoined", task.id()));
    }
    let receipt = serde_json::json!({"exercise":format!("{exercise:?}"),"cleanup":format!("{cleanup:?}"),
        "remaining":remaining,"scope":"Owned same-ID registration race; session/native absence asserted only on successful exercise"});
    let saved = std::fs::write(
        root.join("subnet-registration-result.json"),
        serde_json::to_vec_pretty(&receipt).unwrap(),
    );
    if !matches!(cleanup, Ok(Ok(()))) || !remaining.is_empty() {
        std::mem::forget(pair);
        std::mem::forget(competing_owner);
    }
    assert!(
        matches!(exercise, Ok(Ok(())))
            && matches!(cleanup, Ok(Ok(())))
            && remaining.is_empty()
            && saved.is_ok(),
        "owned subnet registration fixture {}: {receipt}",
        root.display()
    );
}
