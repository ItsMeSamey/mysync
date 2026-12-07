//! Owned Provider/session integration; no remote packet enrollment or native launch.
#[path = "subnet_incoming_tests.rs"]
mod incoming_tests;
#[path = "subnet_registration_tests.rs"]
mod registration_tests;
use super::*;
use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
use crate::service::{Handler, Request, Response};
use centeral_sdk::protocol::{AppRegistration, SessionStatus};
use std::{future::Future, time::Duration};

fn require(value: bool, message: &str) -> Result<()> {
    if value { Ok(()) } else { Err(message.into()) }
}
struct SessionFixture {
    c: DeviceMeshController,
    r: DeviceMeshController,
    cs: CenteralService,
    rs: CenteralService,
    rid: String,
    grant: u64,
}
async fn prepare_session_fixture(pair: &mut OwnedMeshPair) -> Result<SessionFixture> {
    pair.setup_runtime_pair().await?;
    let c = pair.controller(0)?;
    let r = pair.controller(1)?;
    let cs = pair.service(0)?;
    let rs = pair.service(1)?;
    let cid = pair.pair().side(0)?.device_id.clone();
    let rid = pair.pair().side(1)?.device_id.clone();
    require(
        c.subnet_setup_snapshot().await?.phase
            == super::super::DeviceSubnetSetupPhase::NotConfigured,
        "fresh setup snapshot implicitly configured subnet access",
    )?;
    for (controller, remote) in [(&c, &rid), (&r, &cid)] {
        controller
            .enable_subnet_setup(controller.review_subnet_setup(remote).await?)
            .await?;
        controller
            .initialize_subnet_packet_addresses(
                controller.review_subnet_packet_addresses(remote).await?,
            )
            .await?;
    }
    // Ordinary mesh Stop before subnet sessions ever existed must neither create
    // a session journal nor invent recovery debt on the existing Store.
    for (controller, service) in [(&c, &cs), (&r, &rs)] {
        controller.stop().await?;
        let state = service.state.lock().await;
        let owner = service.mesh.caller_owner()?.ok_or("setup owner absent")?;
        require(
            owner
                .subnet_sessions_locked(service, &state, false)?
                .is_none(),
            "ordinary pre-session Stop created a journal or false recovery debt",
        )?;
    }
    let prefix: Ipv4Prefix = "192.168.40.0/24".parse().map_err(|_| "fixture prefix")?;
    r.save_subnet_publication(
        r.review_subnet_publication(&cid, vec![prefix], crate::service::unix_millis() + 600_000)
            .await?,
    )
    .await?;
    r.send_saved_subnet_publication(&cid, 1).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if c.review_subnet_prefix(&rid, prefix).await.is_ok() {
                return Ok::<_, String>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "original publication not observed")??;
    let grant = c
        .approve_subnet_prefix(c.review_subnet_prefix(&rid, prefix).await?)
        .await?
        .grant_revision
        .ok_or("approved grant absent")?;
    c.select_subnet_grants(&rid, &[grant], c.subnet_status().await?.checkpoint_revision)
        .await?;
    Ok(SessionFixture {
        c,
        r,
        cs,
        rs,
        rid,
        grant,
    })
}
async fn exercise(pair: &mut OwnedMeshPair) -> Result<()> {
    let SessionFixture {
        c,
        r,
        cs,
        rs,
        rid,
        grant,
    } = prepare_session_fixture(pair).await?;
    // Registration is shared account state. Wait for its actual synchronization
    // instead of assuming the router's normal registration remains local.
    let app = r.subnet_packet_registration();
    require(
        matches!(
            rs.handle(
                &app.id,
                Request::RegisterApp(AppRegistration {
                    display_name: app.display_name.clone(),
                    protocols: app.protocols.clone(),
                })
            )
            .await,
            Response::App(_)
        ),
        "router packet registration failed",
    )?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if cs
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
    .map_err(|_| "shared packet registration not observed")?;
    let owner = cs.mesh.caller_owner()?.ok_or("original owner absent")?;
    let cancelled = c.review_subnet_connection(&rid, grant).await?;
    require(
        !cancelled.description().creates_packet_registration,
        "review would recreate existing shared registration",
    )?;
    // Exercise actual State admission and shared review cancellation before any
    // Store initialization or SDK mutation, rather than a surrogate stop flag.
    let state = cs.state.lock().await;
    let confirming = c.confirm_subnet_connection(cancelled.clone());
    tokio::pin!(confirming);
    require(
        tokio::time::timeout(Duration::from_millis(20), &mut confirming)
            .await
            .is_err(),
        "confirmation bypassed original State admission",
    )?;
    cancelled.request_stop();
    require(
        tokio::time::timeout(Duration::from_secs(2), &mut confirming)
            .await
            .map_err(|_| "review Stop waited for held State")?
            .is_err(),
        "stopped review admitted work",
    )?;
    require(
        owner.subnet_sessions_locked(&cs, &state, false)?.is_none(),
        "cancelled pre-entry confirmation initialized journal",
    )?;
    drop(state);
    let recovered = c.recover_subnet_confirmation(&cancelled).await?;
    require(
        matches!(
            recovered,
            DeviceSubnetConfirmationRecovery::NotEntered {
                confirmation_error: Some(_)
            }
        ),
        "stopped pre-entry review did not reconcile without unrelated cleanup",
    )?;
    // First fault is initial journal creation; later faults are the exact
    // allocated Intent publication. All pass through public confirm/recovery.
    for (index, fault) in [
        store::Fault::BeforeRename,
        store::Fault::BeforeRename,
        store::Fault::AfterRename,
    ]
    .into_iter()
    .enumerate()
    {
        let failed = c.review_subnet_connection(&rid, grant).await?;
        owner.inject_subnet_session_fault(fault);
        require(
            c.confirm_subnet_connection(failed.clone()).await.is_err(),
            "Store fault did not fail confirmation",
        )?;
        require(
            failed.original_operation().is_none(),
            "failed durable admission published a running owner",
        )?;
        match c.recover_subnet_confirmation(&failed).await? {
            DeviceSubnetConfirmationRecovery::NotEntered { confirmation_error } => {
                require(
                    index == 0 && confirmation_error.is_some(),
                    "allocated uncertainty disappeared as unentered",
                )?;
            }
            DeviceSubnetConfirmationRecovery::Original(original) => {
                require(
                    index != 0,
                    "failed initialization invented an allocated operation",
                )?;
                let outcome = tokio::time::timeout(Duration::from_secs(10), original.join())
                    .await
                    .map_err(|_| "exact failed confirmation cleanup deadline")??;
                require(
                    outcome.whole_joined
                        && outcome.cleanup_error.is_none()
                        && outcome.operation_error.is_some(),
                    "exact confirmation recovery lost error or original cleanup proof",
                )?;
                original.platform_writer_joined().await?; // no native entry was ever recorded
            }
        }
        let state = rs.state.lock().await;
        require(
            !state.sessions.iter().any(|row| row.owner_app == app.id),
            "failed confirmation or recovery opened a session",
        )?;
    }
    // Force the precise interleaving: real allocated save fails, recovery
    // publishes its original handle, then the original confirmation publishes
    // its error. These are the same synchronous claim/error steps used publicly.
    let raced = c.review_subnet_connection(&rid, grant).await?;
    raced.admission.claim_confirmation()?;
    owner.inject_subnet_session_fault(store::Fault::AfterRename);
    let original_error = match c.confirm_subnet_connection_inner(raced.clone()).await {
        Err(error) => error,
        Ok(_) => return Err("raced Store fault did not fail confirmation".into()),
    };
    let DeviceSubnetConfirmationRecovery::Original(recovered) =
        c.recover_subnet_confirmation(&raced).await?
    else {
        return Err("raced allocated intent lost its original owner".into());
    };
    raced.admission.record_failure(original_error.clone())?;
    require(
        c.confirm_subnet_connection(raced.clone()).await.is_err(),
        "duplicate raced confirmation admitted",
    )?;
    let outcome = tokio::time::timeout(Duration::from_secs(10), recovered.join())
        .await
        .map_err(|_| "raced original confirmation cleanup deadline")??;
    require(
        outcome.whole_joined
            && outcome.cleanup_error.is_none()
            && outcome.operation_error.as_ref() == Some(&original_error),
        "recovery publication lost or replaced the first genuine confirmation error",
    )?;
    let review = c.review_subnet_connection(&rid, grant).await?;
    let returned = c.confirm_subnet_connection(review.clone()).await?;
    let operation = returned.operation();
    drop(returned);
    let original = review
        .original_operation()
        .ok_or("lost app delivery lost original owner")?;
    require(
        original.operation() == operation,
        "review recovered a different operation",
    )?;
    require(
        c.confirm_subnet_connection(review.clone()).await.is_err(),
        "consumed review replayed",
    )?;
    let incoming = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let state = rs.state.lock().await;
            let candidates = state
                .sessions
                .iter()
                .filter(|row| row.owner_app == app.id && row.status == SessionStatus::Requested)
                .cloned()
                .collect::<Vec<_>>();
            drop(state);
            match candidates.as_slice() {
                [row] => return Ok::<_, String>(row.clone()),
                [] => {}
                _ => return Err("ambiguous actual incoming sessions".into()),
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "original Open did not reach router")??;
    {
        let state = cs.state.lock().await;
        let journal = owner
            .subnet_sessions_locked(&cs, &state, false)?
            .ok_or("durable journal absent")?;
        let intent = journal
            .records()
            .find(|intent| intent.operation == operation)
            .ok_or("original intent absent")?;
        require(
            intent.entered && !intent.native_entered,
            "Open was not durably entered or native started early",
        )?;
    }
    require(
        matches!(
            rs.handle(
                &app.id,
                Request::AcceptSession {
                    session_id: incoming.id.clone()
                }
            )
            .await,
            Response::Applied
        ),
        "ordinary router Accept failed",
    )?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let snapshot = original.snapshot()?;
            if snapshot.phase == DeviceSubnetConnectionPhase::Negotiating {
                return Ok::<_, String>(());
            }
            if snapshot.cleanup_error.is_some() || snapshot.operation_error.is_some() {
                return Err(format!(
                    "session worker failed before packet negotiation: {snapshot:?}"
                ));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "accepted session never reached negotiation")??;
    require(
        original.snapshot()?.native.is_none(),
        "native owner appeared without router packet negotiation",
    )?;
    {
        let state = cs.state.lock().await;
        let journal = owner
            .subnet_sessions_locked(&cs, &state, false)?
            .ok_or("original journal absent")?;
        let intent = journal
            .records()
            .find(|intent| intent.operation == operation)
            .ok_or("original intent absent")?;
        require(
            !intent.native_entered,
            "native entry was recorded without router negotiation",
        )?;
    }
    // No router packet enrollment exists, so negotiation cannot authorize native
    // activation. Stop must close this actual session and retire its exact intent.
    original.request_stop();
    let outcome = tokio::time::timeout(Duration::from_secs(10), original.join())
        .await
        .map_err(|_| "original session cleanup deadline")??;
    require(
        outcome.whole_joined && outcome.cleanup_error.is_none(),
        "whole original cleanup not joined",
    )?;
    require(
        outcome.operation == operation
            && original.snapshot()?.operation_error == outcome.operation_error,
        "final original operation outcome was lost",
    )?;
    require(
        c.subnet_connections()?.is_empty(),
        "joined original remained in live map",
    )?;
    let state = cs.state.lock().await;
    let journal = owner
        .subnet_sessions_locked(&cs, &state, false)?
        .ok_or("retirement journal absent")?;
    require(
        journal.records().next().is_none() && journal.is_retired(&operation),
        "session cleanup did not acknowledge original retirement",
    )?;
    drop(state);
    for cancel_claim in [true, false] {
        exercise_platform_consumer(&c, &r, &cs, &rs, &rid, grant, cancel_claim).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "owned real Provider/session fixture"]
async fn original_review_session_and_stop_retain_durable_outcome_without_native_launch() {
    let mut pair = OwnedMeshPair::new().expect("owned fixture");
    let root = pair.pair().root().to_path_buf();
    let exercise = {
        let future = exercise(&mut pair);
        tokio::pin!(future);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                future.as_mut().poll(cx)
            })) {
                Ok(value) => value,
                Err(_) => std::task::Poll::Ready(Err(
                    "coordinator fixture panicked; owners retained".into(),
                )),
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
        "remaining":remaining,"scope":"Provider/session plus original platform Consumer writer fixture; no OS descriptor, helper or route; ordinary retained cleanup"});
    let saved = std::fs::write(
        root.join("subnet-connection-result.json"),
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
        "owned subnet coordinator fixture {}: {receipt}",
        root.display()
    );
}

// The same owned pair exercises the platform handoff without a descriptor,
// helper, namespace or route. This function is the original native writer.
async fn exercise_platform_consumer(
    c: &DeviceMeshController,
    r: &DeviceMeshController,
    cs: &CenteralService,
    rs: &CenteralService,
    rid: &str,
    grant: u64,
    cancel_claim: bool,
) -> Result<()> {
    let review = c.review_subnet_connection(rid, grant).await?;
    let prefix = review.description().prefix;
    let original = c.confirm_platform_subnet_consumer(review.clone()).await?;
    let operation = original.operation();
    let mut router = None;
    let mut native = None;
    let exercise = {
        let future = async {
            require(
                review
                    .original_operation()
                    .is_some_and(|handle| handle.operation() == operation),
                "platform confirmation lost its original operation",
            )?;
            require(
                c.confirm_platform_subnet_consumer(review.clone())
                    .await
                    .is_err(),
                "platform confirmation replay created a second operation",
            )?;
            let app = r.subnet_packet_registration();
            let incoming = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let rows = rs
                        .state
                        .lock()
                        .await
                        .sessions
                        .iter()
                        .filter(|row| {
                            row.owner_app == app.id && row.status == SessionStatus::Requested
                        })
                        .cloned()
                        .collect::<Vec<_>>();
                    match rows.as_slice() {
                        [row] => return Ok::<_, String>(row.clone()),
                        [] => {}
                        _ => return Err("ambiguous platform fixture request".into()),
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .map_err(|_| "platform session request deadline")??;
            let cid = cs.state.lock().await.current_device_id.clone();
            let router_review = r
                .review_incoming_subnet_connection(&cid, &incoming.id)
                .await?;
            require(
                r.confirm_platform_subnet_consumer(router_review.clone())
                    .await
                    .is_err(),
                "platform adapter accepted Router authority",
            )?;
            router_review.request_stop(); // no decision or mutation was admitted
            require(
                matches!(
                    rs.handle(
                        &app.id,
                        Request::AcceptSession {
                            session_id: incoming.id.clone()
                        }
                    )
                    .await,
                    Response::Applied
                ),
                "ordinary platform fixture Accept failed",
            )?;
            let cid = cs.state.lock().await.current_device_id.clone();
            let packet_review = r
                .review_subnet_packet_session(&cid, &incoming.id, prefix, grant, false)
                .await?;
            router = Some(r.start_subnet_packet_session(packet_review).await?);
            if cancel_claim {
                // Await the real negotiated, durably entered preparation before
                // taking the State lock that its activation must acquire.
                tokio::time::timeout(
                    Duration::from_secs(10),
                    original.original.wait_platform_prepared(),
                )
                .await
                .map_err(|_| "original platform preparation barrier deadline")??;
                let state = cs.state.lock().await;
                let owner = cs
                    .mesh
                    .caller_owner()?
                    .ok_or("platform Store owner absent")?;
                let journal = owner
                    .subnet_sessions_locked(cs, &state, false)?
                    .ok_or("platform journal absent")?;
                let intent = journal
                    .records()
                    .find(|intent| intent.operation == operation)
                    .ok_or("platform intent absent")?;
                require(
                    intent.native_entered && !intent.native_joined,
                    "State barrier did not bind the actual unjoined preparation",
                )?;
                let before = intent.clone();
                let mut claim = Box::pin(original.claim_platform_consumer());
                // Poll exactly once, with State still held. The preparation mutex
                // is uncontended; activation's actual validate_current State wait
                // is the pending point, not an elapsed-time proxy or test flag.
                std::future::poll_fn(|cx| {
                    std::task::Poll::Ready(match claim.as_mut().poll(cx) {
                        std::task::Poll::Pending => Ok(()),
                        std::task::Poll::Ready(_) => {
                            Err("claim bypassed the original held State".to_owned())
                        }
                    })
                })
                .await?;
                drop(claim); // cancel that same entered claim while State is held
                let mut replay = Box::pin(original.claim_platform_consumer());
                std::future::poll_fn(|cx| {
                    std::task::Poll::Ready(match replay.as_mut().poll(cx) {
                        std::task::Poll::Ready(Err(_)) => Ok(()),
                        _ => Err(
                            "cancelled preparation remained claimable or waited for State"
                                .to_owned(),
                        ),
                    })
                })
                .await?;
                drop(replay);
                // No lease was delivered and no OS writer existed. Prepared Drop
                // abandoned admission, but did not publish a native join itself.
                require(
                    native.is_none(),
                    "cancelled claim delivered a native data capability",
                )?;
                original.prepare_platform_consumer_stop().await?;
                let unchanged = owner
                    .subnet_sessions_locked(cs, &state, false)?
                    .ok_or("cancelled journal absent")?;
                require(
                    unchanged
                        .records()
                        .find(|intent| intent.operation == operation)
                        == Some(&before),
                    "claim cancellation invented a durable native join while State was held",
                )?;
                drop(state);
                return Ok::<_, String>(());
            }
            native = Some(
                tokio::time::timeout(Duration::from_secs(10), original.claim_platform_consumer())
                    .await
                    .map_err(|_| "platform preparation deadline")??,
            );
            let lane = native.as_ref().ok_or("original platform lane absent")?;
            require(
                original.claim_platform_consumer().await.is_err(),
                "platform preparation was claimed twice",
            )?;
            let plan = lane.plan();
            require(
                plan.role == packets::DeviceSubnetNativeRole::Consumer
                    && plan.prefix == prefix
                    && plan.grant_revision == grant
                    && plan.remote_device == rid
                    && plan.local_address == plan.consumer_address
                    && plan.session == incoming.id,
                "platform handoff changed the original Consumer plan",
            )?;
            require(
                lane.status()?.transit == crate::service::DeviceSubnetTransit::Unsupported,
                "platform handoff claimed native support",
            )?;
            lane.validate_current().await?;
            let mut bytes = vec![0u8; 28];
            bytes[0] = 0x45;
            bytes[2..4].copy_from_slice(&28u16.to_be_bytes());
            bytes[8] = 64;
            bytes[9] = 17;
            bytes[12..16].copy_from_slice(&[192, 168, 40, 7]);
            bytes[16..20].copy_from_slice(&plan.consumer_address.octets());
            bytes[20..28].copy_from_slice(&[0x23, 0x45, 0x34, 0x56, 0, 8, 0, 0]);
            let mut sum = bytes[..20]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|p| u32::from(u16::from_be_bytes(*p)))
                .sum::<u32>();
            while sum > 0xffff {
                sum = (sum & 0xffff) + (sum >> 16);
            }
            bytes[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
            router
                .as_ref()
                .ok_or("router packet owner absent")?
                .send_packet(bytes)
                .await?;
            let write = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Some(write) = lane.poll().await? {
                        return Ok::<_, String>(write);
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .map_err(|_| "platform original packet deadline")??;
            require(
                lane.poll().await? == Some(write),
                "lost platform poll changed original write identity",
            )?;
            original.request_stop();
            require(
                lane.validate_current().await.is_err(),
                "stopped platform Consumer kept admission",
            )?;
            require(
                tokio::time::timeout(
                    Duration::from_secs(2),
                    original.prepare_platform_consumer_stop(),
                )
                .await
                .map_err(|_| "pre-drain platform Stop waited on its own writer")?
                .is_err(),
                "pre-drain platform Stop accepted an unjoined writer",
            )?;
            let pending = tokio::time::timeout(Duration::from_secs(10), original.join())
                .await
                .map_err(|_| "unjoined platform operation blocked instead of retaining debt")??;
            require(
                !pending.whole_joined
                    && pending.cleanup_error.is_some()
                    && lane.status()?.pending_write,
                "whole session joined before its original platform writer",
            )?;
            require(
                lane.status()?.written == 0 && lane.status()?.unknown_delivery == 0,
                "Stop fabricated native delivery or join",
            )?;
            Ok::<_, String>(())
        };
        tokio::pin!(future);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                future.as_mut().poll(cx)
            })) {
                Ok(value) => value,
                Err(_) => std::task::Poll::Ready(Err(
                    "platform writer fixture panicked; originals retained".into(),
                )),
            }
        });
        tokio::time::timeout(Duration::from_secs(40), guarded).await
    };
    // The original synchronous test writer has returned. No OS descriptor ever
    // existed. Only now may its outstanding write become unknown and drain.
    let joined = original.platform_writer_joined().await;
    let status = native.as_ref().map(|lane| lane.status()).transpose();
    drop(native.take());
    let closed = tokio::time::timeout(Duration::from_secs(10), original.join()).await;
    let router_closed = if let Some(router) = router {
        tokio::time::timeout(Duration::from_secs(10), router.stop())
            .await
            .map_err(|_| "router packet fixture cleanup deadline".to_owned())
            .and_then(|r| r)
    } else {
        Ok(())
    };
    exercise.map_err(|_| "platform writer fixture deadline")??;
    joined?;
    router_closed?;
    let status = status?;
    if cancel_claim {
        require(
            status.is_none(),
            "pre-activation cancellation fabricated a native writer receipt",
        )?;
    } else {
        let status = status.ok_or("platform status absent")?;
        require(
            status.writer_joined && status.unknown_delivery == 1 && !status.pending_write,
            "actual platform writer join lost unknown delivery",
        )?;
    }
    require(
        closed
            .map_err(|_| "platform whole cleanup deadline")??
            .whole_joined,
        "platform session/journal cleanup did not finish after actual writer join",
    )?;
    Ok(())
}
