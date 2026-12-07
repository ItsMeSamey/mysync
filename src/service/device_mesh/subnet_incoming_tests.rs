//! Future owned Provider fixture: consumer uses SDK Open only, never a native coordinator.
use super::*;
use centeral_sdk::protocol::{SessionTransport, Target};

async fn open_incoming(f: &SessionFixture) -> Result<SessionRecord> {
    let review = f.c.review_subnet_connection(&f.rid, f.grant).await?;
    let terms = review
        .admission
        .input
        .lock()
        .map_err(|_| "review poisoned")?
        .as_ref()
        .ok_or("review consumed")?
        .authority
        .terms
        .clone();
    let app = f.r.subnet_packet_registration();
    let Response::Session(outgoing) =
        f.cs.handle(
            &app.id,
            Request::OpenSession {
                target: Target::device(f.rid.clone()),
                protocol: app.protocols[0].clone(),
                transport: SessionTransport::Datagram,
                metadata: worker::session_metadata(&terms)?,
            },
        )
        .await
    else {
        return Err("ordinary consumer Open failed".into());
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(incoming) =
                f.rs.state
                    .lock()
                    .await
                    .sessions
                    .iter()
                    .find(|row| row.id == outgoing.id && row.status == SessionStatus::Requested)
                    .cloned()
            {
                return Ok::<_, String>(incoming);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "incoming request was not delivered")?
}
async fn close_from_consumer(f: &SessionFixture, incoming: &SessionRecord) -> Result<()> {
    let app = f.c.subnet_packet_registration();
    require(
        f.cs.handle(
            &app.id,
            Request::CloseSession {
                session_id: incoming.id.clone(),
            },
        )
        .await
            == Response::Applied,
        "ordinary consumer Close failed",
    )?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if f.rs.state.lock().await.sessions.iter().any(|row| {
                row.id == incoming.id
                    && matches!(row.status, SessionStatus::Closed | SessionStatus::Rejected)
            }) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "consumer closure was not observed".to_owned())
}
async fn incoming_exercise(pair: &mut OwnedMeshPair) -> Result<()> {
    let f = prepare_session_fixture(pair).await?;
    let cid = pair.pair().side(0)?.device_id.clone();
    let app = f.r.subnet_packet_registration();
    require(
        matches!(
            f.rs.handle(
                &app.id,
                Request::RegisterApp(AppRegistration {
                    display_name: app.display_name.clone(),
                    protocols: app.protocols.clone(),
                })
            )
            .await,
            Response::App(_)
        ),
        "packet registration failed",
    )?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if f.cs
                .state
                .lock()
                .await
                .apps
                .iter()
                .any(|current| current == &app)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "shared registration not observed")?;
    let owner = f.rs.mesh.caller_owner()?.ok_or("router owner absent")?;

    // Reading and cancelling an incoming review must preserve the real request.
    let cancelled_session = open_incoming(&f).await?;
    let listed = f.r.incoming_subnet_connection_requests(&cid).await?;
    require(
        listed.len() == 1
            && !listed[0].consumer
            && listed[0].remote_device == cid
            && listed[0].incoming_session.as_deref() == Some(cancelled_session.id.as_str()),
        "incoming inventory did not retain exact selected-device request",
    )?;
    let cancelled =
        f.r.review_incoming_subnet_connection(&cid, &cancelled_session.id)
            .await?;
    require(
        !cancelled.description().consumer
            && cancelled.description().incoming_session.as_deref()
                == Some(cancelled_session.id.as_str())
            && cancelled.description().transit == crate::service::DeviceSubnetTransit::Unsupported,
        "incoming review misreported role or readiness",
    )?;
    let state = f.rs.state.lock().await;
    require(
        owner
            .subnet_sessions_locked(&f.rs, &state, false)?
            .is_none(),
        "read-only review created journal",
    )?;
    let confirming = f.r.confirm_subnet_connection(cancelled.clone());
    tokio::pin!(confirming);
    require(
        tokio::time::timeout(Duration::from_millis(20), &mut confirming)
            .await
            .is_err(),
        "confirmation bypassed held State",
    )?;
    cancelled.request_stop();
    require(
        tokio::time::timeout(Duration::from_secs(2), &mut confirming)
            .await
            .map_err(|_| "cancel waited behind State")?
            .is_err(),
        "cancelled incoming review was accepted",
    )?;
    require(
        owner
            .subnet_sessions_locked(&f.rs, &state, false)?
            .is_none(),
        "cancelled review initialized journal",
    )?;
    require(
        state
            .sessions
            .iter()
            .find(|row| row.id == cancelled_session.id)
            == Some(&cancelled_session),
        "review cancellation changed request",
    )?;
    drop(state);
    close_from_consumer(&f, &cancelled_session).await?;
    require(
        f.r.incoming_subnet_connection_requests(&cid)
            .await?
            .is_empty(),
        "closed incoming request remained reviewable",
    )?;

    // Drop the actual decline caller after durable enrollment while the worker
    // waits at its original registration gate. The published owner must finish it.
    let lost_session = open_incoming(&f).await?;
    let lost =
        f.r.review_incoming_subnet_connection(&cid, &lost_session.id)
            .await?;
    let gate = f.rs.controlled.registration_gate.lock().await;
    let mut declining = Box::pin(f.r.decline_subnet_connection(lost.clone()));
    require(
        tokio::time::timeout(Duration::from_millis(20), &mut declining)
            .await
            .is_err(),
        "decline did not wait for original registration gate",
    )?;
    let retained = lost
        .original_operation()
        .ok_or("entered decline did not publish original owner")?;
    tokio::time::timeout(
        Duration::from_secs(2),
        retained.original.wait_registration_attempt(),
    )
    .await
    .map_err(|_| "decline worker did not reach original gate")?;
    drop(declining);
    require(
        retained.snapshot()?.native.is_none(),
        "waiting decline started native work",
    )?;
    drop(gate);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if f.rs
                .state
                .lock()
                .await
                .sessions
                .iter()
                .any(|row| row.id == lost_session.id && row.status == SessionStatus::Rejected)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "lost decline caller lost original rejection")?;
    let retained_outcome = retained.join().await?;
    require(
        retained_outcome.whole_joined
            && retained_outcome.operation_error.is_none()
            && retained_outcome.cleanup_error.is_none()
            && lost
                .original_operation()
                .is_some_and(|current| current.operation() == retained_outcome.operation),
        "lost decline delivery replaced or abandoned ownership",
    )?;

    // A locally declined request is terminal before cleanup retires its exact intent.
    let declined_session = open_incoming(&f).await?;
    let declined =
        f.r.review_incoming_subnet_connection(&cid, &declined_session.id)
            .await?;
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        f.r.decline_subnet_connection(declined.clone()),
    )
    .await
    .map_err(|_| "original decline did not settle")??;
    require(
        outcome.whole_joined
            && outcome.operation_error.is_none()
            && outcome.cleanup_error.is_none(),
        "decline did not preserve successful local decision and cleanup",
    )?;
    let original = declined
        .original_operation()
        .ok_or("decline lost original owner")?;
    require(
        original.operation() == outcome.operation && original.snapshot()?.native.is_none(),
        "decline changed operation or started native work",
    )?;
    require(
        f.r.confirm_subnet_connection(declined.clone())
            .await
            .is_err(),
        "accepted an already declined review",
    )?;
    require(
        f.r.decline_subnet_connection(declined).await.is_err(),
        "decline was replayed",
    )?;
    let state = f.rs.state.lock().await;
    require(
        state
            .sessions
            .iter()
            .any(|row| row.id == declined_session.id && row.status == SessionStatus::Rejected),
        "decline did not preserve actual local Rejected status",
    )?;
    let journal = owner
        .subnet_sessions_locked(&f.rs, &state, false)?
        .ok_or("decline journal absent")?;
    require(
        journal.is_retired(&outcome.operation) && journal.records().next().is_none(),
        "decline intent was not retired",
    )?;
    drop(state);

    // The exact still-requested record is rechecked before allocation.
    let stale_session = open_incoming(&f).await?;
    let stale =
        f.r.review_incoming_subnet_connection(&cid, &stale_session.id)
            .await?;
    close_from_consumer(&f, &stale_session).await?;
    require(
        f.r.confirm_subnet_connection(stale.clone()).await.is_err(),
        "closed incoming request was accepted",
    )?;
    require(
        stale.original_operation().is_none(),
        "stale incoming request allocated worker",
    )?;

    // SDK Open leaves the consumer without packet enrollment, so acceptance can
    // test the real router owner without allowing either side to launch a helper.
    let accepted_session = open_incoming(&f).await?;
    let accepted =
        f.r.review_incoming_subnet_connection(&cid, &accepted_session.id)
            .await?;
    let returned = f.r.confirm_subnet_connection(accepted.clone()).await?;
    let operation = returned.operation();
    drop(returned);
    let original = accepted
        .original_operation()
        .ok_or("lost accept delivery lost owner")?;
    require(
        original.operation() == operation,
        "accepted review recovered replacement owner",
    )?;
    require(
        f.r.decline_subnet_connection(accepted).await.is_err(),
        "decline competed after acceptance",
    )?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let snapshot = original.snapshot()?;
            if snapshot.phase == DeviceSubnetConnectionPhase::Negotiating {
                return Ok::<_, String>(());
            }
            if snapshot.operation_error.is_some() || snapshot.cleanup_error.is_some() {
                return Err("router owner failed before negotiation".into());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "accepted router never enrolled packets")??;
    require(
        original.snapshot()?.native.is_none(),
        "router acceptance launched native owner",
    )?;
    {
        let state = f.rs.state.lock().await;
        let journal = owner
            .subnet_sessions_locked(&f.rs, &state, false)?
            .ok_or("router journal absent")?;
        let intent = journal
            .records()
            .find(|intent| intent.operation == operation)
            .ok_or("router intent absent")?;
        require(
            intent.entered
                && intent.session.as_deref() == Some(accepted_session.id.as_str())
                && !intent.native_entered,
            "router session was not durably bound without native entry",
        )?;
    }
    // Stop alone retains the original slot, even if asynchronous cleanup has begun.
    // A fresh review cannot replace that owner until the whole original join.
    original.request_stop();
    require(
        f.r.review_incoming_subnet_connection(&cid, &accepted_session.id)
            .await
            .err()
            .as_deref()
            == Some("Original subnet connection remains owned; stop and join it first"),
        "Stop request admitted replacement before whole original join",
    )?;
    let outcome = original.join().await?;
    require(
        outcome.whole_joined
            && outcome.cleanup_error.is_none()
            && f.r.subnet_connections()?.is_empty(),
        "explicit Router Stop did not join its exact whole operation",
    )?;

    let restarted_session = open_incoming(&f).await?;
    require(
        restarted_session.id != accepted_session.id,
        "fresh request reused old session",
    )?;
    let restarted_review =
        f.r.review_incoming_subnet_connection(&cid, &restarted_session.id)
            .await?;
    let restarted = f.r.confirm_subnet_connection(restarted_review).await?;
    require(
        restarted.operation() != operation,
        "fresh review reused retired operation identity",
    )?;
    // The actual caller epoch retirement still owns the fresh worker's cleanup.
    f.r.stop().await?;
    let restarted_outcome = restarted.join().await?;
    require(
        restarted_outcome.whole_joined
            && restarted_outcome.cleanup_error.is_none()
            && f.r.subnet_connections()?.is_empty(),
        "fresh Router operation did not retire through caller Stop",
    )?;

    let stale_epoch_session = open_incoming(&f).await?;
    let stale_epoch =
        f.r.review_incoming_subnet_connection(&cid, &stale_epoch_session.id)
            .await?;
    f.r.stop().await?;
    require(
        f.r.confirm_subnet_connection(stale_epoch.clone())
            .await
            .is_err(),
        "retired caller epoch accepted stale review",
    )?;
    require(
        stale_epoch.original_operation().is_none(),
        "stale epoch allocated router owner",
    )?;
    close_from_consumer(&f, &stale_epoch_session).await?;

    let publication_session = open_incoming(&f).await?;
    let publication_review =
        f.r.review_incoming_subnet_connection(&cid, &publication_session.id)
            .await?;
    f.r.save_subnet_publication(
        f.r.review_subnet_publication(
            &cid,
            vec![publication_review.description().prefix],
            crate::service::unix_millis() + 600_000,
        )
        .await?,
    )
    .await?;
    require(
        f.r.confirm_subnet_connection(publication_review.clone())
            .await
            .is_err(),
        "changed router publication accepted stale request",
    )?;
    require(
        publication_review.original_operation().is_none(),
        "changed publication allocated router owner",
    )?;
    close_from_consumer(&f, &publication_session).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "owned incoming-router Provider fixture; no consumer coordinator or native launch"]
async fn incoming_router_reviews_cancel_decline_accept_and_retire_original_session() {
    let mut pair = OwnedMeshPair::new().expect("owned fixture");
    let root = pair.pair().root().to_path_buf();
    let exercise = {
        let future = incoming_exercise(&mut pair);
        tokio::pin!(future);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                future.as_mut().poll(cx)
            })) {
                Ok(value) => value,
                Err(_) => {
                    std::task::Poll::Ready(Err("incoming fixture panicked; owners retained".into()))
                }
            }
        });
        tokio::time::timeout(Duration::from_secs(90), guarded).await
    };
    let cleanup = tokio::time::timeout(Duration::from_secs(60), async {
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
        let errors: Vec<_> = [first, second, fixture]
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
    let remaining = pair.owned_remaining();
    let receipt = serde_json::json!({"exercise":format!("{exercise:?}"),"cleanup":format!("{cleanup:?}"),
        "remaining":remaining,"scope":"incoming router local decisions and retained cleanup; no native route or remote decision receipt claim"});
    let saved = std::fs::write(
        root.join("subnet-incoming-result.json"),
        serde_json::to_vec_pretty(&receipt).unwrap(),
    );
    if !matches!(cleanup, Ok(Ok(()))) || !remaining.is_empty() {
        std::mem::forget(pair);
    }
    assert!(
        matches!(exercise, Ok(Ok(())))
            && matches!(cleanup, Ok(Ok(())))
            && remaining.is_empty()
            && saved.is_ok(),
        "owned incoming router fixture {}: {receipt}",
        root.display()
    );
}
