//! Actual owned native durable review/root constructor, no production Android
//! Binder claim. Real independent MIT owned root fixture hello supplies the
//! synthetic local tested grant/root identity; no file effect/open attempted.
use super::*;
use crate::service::{
    android_upload_e2e_broker::{ChildOwner, Incoming},
    android_upload_platform_review::AndroidUploadPlatformReview,
    loopback_goodput::paired_fixture::OwnedMeshPair,
};
use std::{
    future::Future,
    path::{Path, PathBuf},
    time::Duration,
};
const BROKER_SHA: &str = "458c5a43f3d1d20f35840827c14f28f40a7740ec03a8e0dffcbfdf1b07f4fc69";
fn fail(e: impl std::fmt::Display) -> String {
    e.to_string()
}
fn require(ok: bool, msg: &str) -> Result<()> {
    if ok { Ok(()) } else { Err(msg.into()) }
}
async fn actual_review(
    service: &CenteralService,
    controller: &AndroidUploadPlatformReview,
    draft: &str,
    dir: &Path,
) -> Result<(ReviewedRoot, CurrentRootObservation)> {
    let targets = controller.review_targets().await?;
    require(targets.len() == 1, "Owned target roster differs")?;
    let target = serde_json::to_value(&targets[0]).map_err(fail)?;
    let token = target
        .get("review_token")
        .and_then(|v| v.as_str())
        .ok_or("Actual displayed review token absent")?;
    let profile = upload::UploadProfile::streaming_with_chunk_bytes(32768).map_err(fail)?;
    let receipt = controller.prepare_receipt(draft, token, profile).await?;
    let owner = receipt.target.owner.clone();
    let native_draft = {
        let state = service.state.lock().await;
        Draft::from_native_receipt(service, &state, receipt)?
    };
    let scope = {
        let state = service.state.lock().await;
        native_draft.review_request(service, &state, &owner)?
    };
    let broker = PathBuf::from(
        std::env::var_os("CENTERAL_OWNED_MIT_BROKER").ok_or("Actual owned MIT fixture absent")?,
    );
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .map_err(fail)?;
    let mut process = ChildOwner::spawn(&broker, BROKER_SHA, dir)?;
    let Incoming::Hello {
        grant,
        root_identity,
        profile: actual_profile,
    } = process.settle().await?
    else {
        return Err("Actual owned broker root review absent".into());
    };
    require(
        actual_profile == scope.profile,
        "Actual selected root profile differs",
    )?;
    // No actual external open/lease/file effect on publication tests. The owned
    // test broker generated and probed the fixture root, not an Android signer.
    process.finish(false)?;
    let observed = CurrentRootObservation {
        owner: owner.clone(),
        package: MYFM_PACKAGE.into(),
        signer: MYFM_SIGNER.into(),
        grant: grant.clone(),
        root_identity: root_identity.clone(),
    };
    let reviewed = {
        let state = service.state.lock().await;
        native_draft
            .finalize(
                service,
                &state,
                MyFmReviewedRoot {
                    draft: draft.into(),
                    scope,
                    owner,
                    package: MYFM_PACKAGE.into(),
                    signer: MYFM_SIGNER.into(),
                    grant,
                    root_identity,
                },
            )
            .map_err(|rejected| rejected.reason)?
    };
    Ok((reviewed, observed))
}
struct BlockRegistry {
    path: PathBuf,
    backup: PathBuf,
}
impl BlockRegistry {
    fn block(service: &CenteralService) -> Result<Self> {
        let path = state_path(&service.base_path);
        let backup = path.with_extension("owned-registry-backup");
        std::fs::rename(&path, &backup).map_err(fail)?;
        if let Err(error) = std::fs::create_dir(&path) {
            let _ = std::fs::rename(&backup, &path);
            return Err(fail(error));
        }
        Ok(Self { path, backup })
    }
}
impl Drop for BlockRegistry {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.path);
        let _ = std::fs::rename(&self.backup, &self.path);
    }
}
async fn exercise(pair: &mut OwnedMeshPair) -> Result<()> {
    pair.setup_runtime_pair().await?;
    let runtime = pair.android_upload_test_runtime(0)?;
    let service = pair.service(0)?;
    let local = pair.pair().side(0)?;
    let visitor = pair.pair().client(1, wire::APP).await?;
    let host = pair.pair().client(0, wire::APP).await?;
    // Actual app registration contains upload protocol alone: no read export
    // protocol or `FolderPolicy` required for the dedicated constructor.
    host.register_app(
        "Owned distinct upload-only root",
        vec![upload::PROTOCOL.into()],
    )
    .await
    .map_err(fail)?;
    let registration = {
        let state = service.state.lock().await;
        service
            .app_registration_binding(&state, wire::APP)
            .map_err(|_| "Native registration unavailable")?
            .ok_or("Native registration absent")?
    };
    loop {
        let current = {
            let state = service.state.lock().await;
            service
                .app_registration_binding(&state, wire::APP)
                .map_err(|_| "Native registration unavailable")?
        };
        require(
            current.as_ref() == Some(&registration),
            "Native original registration changed",
        )?;
        if let Some(seen) = visitor.app_registration_binding().await.map_err(fail)? {
            if seen.account_public_key == registration.account_public_key
                && seen.app == registration.app
                && seen.registration_revision == registration.registration_revision
            {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let ce = pair.pair().root().join("owned-central-ce");
    let files = ce.join("files");
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&ce)
        .map_err(fail)?;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&files)
        .map_err(fail)?;
    let controller = runtime
        .android_upload_platform_review(
            &local.account_id,
            &"a".repeat(64),
            1,
            1,
            &"b".repeat(64),
            12345,
            &"c".repeat(64),
            &files,
        )
        .await?;
    let registry = ActiveRootRegistry::new();
    let first = "1".repeat(64);
    let (reviewed, observed) = actual_review(
        &service,
        &controller,
        &first,
        &pair.pair().root().join("owned-upload-root-positive"),
    )
    .await?;
    let receipt = {
        let mut state = service.state.lock().await;
        registry
            .publish(&service, &mut state, reviewed, &observed)
            .map_err(|_| "Actual dedicated root publication failed")?
    };
    require(
        receipt.published && receipt.draft == first && receipt.approval.app == wire::APP,
        "Original publication receipt changed",
    )?;
    let before = std::fs::read(state_path(&service.base_path)).map_err(fail)?;
    {
        let state = service.state.lock().await;
        require(
            registry.status(&service, &state, &first, &observed)? == receipt,
            "Exact original status readback changed",
        )?;
        require(
            !CenteralService::app_accepts_protocol(
                &state,
                wire::APP,
                centeral_sdk::live_folder::PROTOCOL,
            ),
            "Upload-only constructor inferred read protocol",
        )?;
        let key = ResourceKey {
            app_id: receipt.approval.app.clone(),
            resource_id: receipt.approval.resource.clone(),
        };
        let entity = resource_entity_id(&key);
        require(
            !state.resources.iter().any(|r| r.key == key)
                && !state.resource_owners.contains_key(&entity)
                && !state.folder_advertisements.contains_key(&entity)
                && !state.folder_upload_offers.contains_key(&entity),
            "Dedicated private metadata leaked generic/read advertisement",
        )?;
        let projected = CenteralService::encode_account_state_frame(&state)?;
        require(
            !projected
                .windows(key.resource_id.len())
                .any(|v| v == key.resource_id.as_bytes()),
            "Dedicated private root leaked account projection",
        )?;
    }
    require(
        std::fs::read(state_path(&service.base_path)).map_err(fail)? == before,
        "Status-only readback rewrote native registry",
    )?;
    let token = serde_json::to_value(controller.review_targets().await?.remove(0))
        .map_err(fail)?
        .get("review_token")
        .and_then(|v| v.as_str())
        .ok_or("Original review token absent")?
        .to_owned();
    require(
        controller
            .prepare_receipt(&first, &token, receipt.approval.profile)
            .await
            .is_err(),
        "Repeated finalize draft recreated resource",
    )?;
    // Actual registry blocked prior to commit; preserve exact original draft and
    // actual acquired synthetic grant in returned UnpublishedRoot, no root row.
    let second = "2".repeat(64);
    let (reviewed, second_observed) = actual_review(
        &service,
        &controller,
        &second,
        &pair.pair().root().join("owned-upload-root-uncommitted"),
    )
    .await?;
    {
        let blocked = BlockRegistry::block(&service)?;
        let mut state = service.state.lock().await;
        let failed = registry
            .publish(&service, &mut state, reviewed, &second_observed)
            .err()
            .ok_or("Blocked registry published root")?;
        require(
            matches!(failed.error, RootPublicationError::Uncommitted)
                && failed.original.review.grant == second_observed.grant
                && !android_upload_reservations::test_root_exists(&state, &second),
            "Uncommitted root lost original grant or created root",
        )?;
        drop(state);
        drop(blocked);
    }
    // Actual persistence succeeded, injected directory barrier failed. Exact
    // cold original debt is retained; no registry ActiveRoot or offer.
    let third = "3".repeat(64);
    let (reviewed, third_observed) = actual_review(
        &service,
        &controller,
        &third,
        &pair.pair().root().join("owned-upload-root-uncertain"),
    )
    .await?;
    {
        let mut state = service.state.lock().await;
        let input = RootInstallInput {
            draft: third.clone(),
            scope: reviewed.draft.scope.clone(),
            grant: reviewed.review.grant.clone(),
            root_identity: reviewed.review.root_identity.clone(),
        };
        let failed = android_upload_reservations::test_install_with_failed_directory_barrier(
            &service,
            &mut state,
            &reviewed.draft.receipt,
            input,
        );
        require(
            matches!(failed, Err(RootPublicationError::CommittedUnconfirmed)),
            "Actual post-commit fault did not retain uncertainty",
        )?;
        require(
            android_upload_reservations::test_root_cold_retired(&state, &third)
                && registry
                    .status(&service, &state, &third, &third_observed)
                    .is_err(),
            "Unconfirmed root became active",
        )?;
        let mut cold = load_state(&service.base_path, service.state_key.as_ref())?;
        android_upload_reservations::recover_cold(&mut cold)?;
        require(
            android_upload_reservations::test_root_cold_retired(&cold, &third),
            "Cold startup revived original root debt",
        )?;
    }
    // Actual directory barrier held under the identical original FGS gate.
    // A concurrent original close requests immediate stop, then waits for
    // the gate; durable root publication must return no active owner.
    let racing = "5".repeat(64);
    let (reviewed, racing_observed) = actual_review(
        &service,
        &controller,
        &racing,
        &pair.pair().root().join("owned-upload-root-stop-race"),
    )
    .await?;
    {
        let mut state = service.state.lock().await;
        std::thread::scope(|scope| -> Result<()> {
            let (start, wait_start) = std::sync::mpsc::channel();
            let (stopped, wait_stopped) = std::sync::mpsc::channel();
            let controller_ref = &controller;
            let closer = scope.spawn(move || {
                if wait_start.recv_timeout(Duration::from_secs(5)).is_ok() {
                    controller_ref.request_stop();
                    let _ = stopped.send(());
                    controller_ref.close_admission();
                }
            });
            let failed = registry
                .publish_with_barrier(&service, &mut state, reviewed, &racing_observed, |path| {
                    if !controller.test_admission_held() {
                        return Err("Original FGS gate absent during actual root barrier".into());
                    }
                    start.send(()).map_err(fail)?;
                    wait_stopped
                        .recv_timeout(Duration::from_secs(5))
                        .map_err(fail)?;
                    sync_service_state_directory(path)
                })
                .err()
                .ok_or("Stop during root barrier published an active owner")?;
            closer.join().map_err(|_| "Original FGS closer panicked")?;
            require(
                matches!(failed.error, RootPublicationError::Denied)
                    && android_upload_reservations::test_root_cold_retired(&state, &racing)
                    && registry
                        .status(&service, &state, &racing, &racing_observed)
                        .is_err(),
                "Stop during actual directory barrier admitted stale output or lost debt",
            )
        })?;
    }
    // Actual original FGS admission closed and a distinct native platform owner
    // captured. It cannot adopt old receipt even with original token strings.
    controller.close_admission();
    let replacement = runtime
        .android_upload_platform_review(
            &local.account_id,
            &"d".repeat(64),
            2,
            2,
            &"e".repeat(64),
            12345,
            &"c".repeat(64),
            &files,
        )
        .await?;
    let target =
        serde_json::to_value(replacement.review_targets().await?.remove(0)).map_err(fail)?;
    let token = target
        .get("review_token")
        .and_then(|v| v.as_str())
        .ok_or("Replacement review token absent")?;
    let replacement_receipt = replacement
        .prepare_receipt(&"4".repeat(64), token, receipt.approval.profile)
        .await?;
    let replacement_owner = replacement_receipt.target.owner.clone();
    let forged = CurrentRootObservation {
        owner: replacement_owner.clone(),
        package: MYFM_PACKAGE.into(),
        signer: MYFM_SIGNER.into(),
        grant: observed.grant.clone(),
        root_identity: observed.root_identity.clone(),
    };
    {
        let mut state = service.state.lock().await;
        require(
            registry.status(&service, &state, &first, &forged).is_err()
                && registry.root_for_original(&first, &forged).is_err()
                && registry
                    .retire_original(&service, &mut state, &first, &replacement_owner)
                    .is_err(),
            "Replacement FGS owner adopted original root",
        )?;
        require(
            !registry
                .status(&service, &state, &first, &observed)?
                .published,
            "Old stopped FGS retained active publication",
        )?;
        let retired = registry
            .retire_original(&service, &mut state, &first, &observed.owner)
            .map_err(|_| "Actual original root retirement failed")?;
        require(
            retired.offer_withdrawn
                && retired.native_admission_stopped
                && retired.native_sessions_joined
                && android_upload_reservations::test_root_cold_retired(&state, &first),
            "Exact original root retirement did not persist",
        )?;
    }
    replacement.close_admission();
    Ok(())
}
#[tokio::test]
#[ignore = "actual owned native upload-only constructor + MIT fixture root probe, no physical Android/Binder activation"]
async fn actual_dedicated_root_publication_status_faults_and_replaced_owner() {
    let mut pair = OwnedMeshPair::new().expect("owned runtime pair");
    let result = {
        let f = exercise(&mut pair);
        tokio::pin!(f);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f.as_mut().poll(cx))) {
                Ok(value) => value,
                Err(_) => {
                    std::task::Poll::Ready(Err("Owned dedicated root fixture panicked".into()))
                }
            }
        });
        tokio::time::timeout(Duration::from_secs(150), guarded).await
    };
    let cleanup = tokio::time::timeout(Duration::from_secs(75), pair.cleanup()).await;
    assert!(
        matches!(cleanup, Ok(Ok(()))),
        "Owned dedicated root cleanup failed: {:?}",
        pair.owned_remaining()
    );
    assert!(
        matches!(result, Ok(Ok(()))),
        "Owned dedicated root failed: {result:?}"
    );
}

/// Actual encrypted dedicated direct discovery and durable original initial
/// Open. Test-only Hello capability, native FGS probe/observation seam only;
/// no Android/Binder activation or file mutation. Replaced transport must not
/// replay original marked outgoing row or reissue selected token.
async fn exercise_direct_discovery(pair: &mut OwnedMeshPair) -> Result<()> {
    use crate::service::android_upload_discovery_host::{HostObservationWork, NativeHostEndpoint};
    use centeral_sdk::protocol::SessionOperationId;
    pair.setup_runtime_pair().await?;
    let host_service = pair.service(0)?;
    let requester_service = pair.service(1)?;
    host_service
        .android_upload_test_advertise
        .store(true, std::sync::atomic::Ordering::Release);
    requester_service
        .android_upload_test_advertise
        .store(true, std::sync::atomic::Ordering::Release);
    pair.replace_keyboard_test_transport().await?;
    let local = pair.pair().side(0)?;
    let remote = pair.pair().side(1)?;
    let host_peer = decode_public_key(&local.device_id)?;
    let visitor_peer = decode_public_key(&remote.device_id)?;
    let host = pair.pair().client(0, wire::APP).await?;
    let requester = pair
        .pair()
        .client(1, wire::APP)
        .await?
        .pin_provider_generation()
        .await
        .map_err(fail)?;
    host.register_app(
        "Owned upload-only direct discovery",
        vec![upload::PROTOCOL.into()],
    )
    .await
    .map_err(fail)?;
    let registration = host
        .app_registration_binding()
        .await
        .map_err(fail)?
        .ok_or("Original host registration absent")?;
    loop {
        if requester
            .app_registration_binding()
            .await
            .map_err(fail)?
            .as_ref()
            .is_some_and(|r| {
                r.account_public_key == registration.account_public_key
                    && r.app == registration.app
                    && r.registration_revision == registration.registration_revision
            })
        {
            let left = {
                let state = host_service.state.lock().await;
                host_service
                    .android_upload_discovery
                    .with_capability(&host_service, &state, visitor_peer, |_| Ok(()))
                    .is_ok()
            };
            let right = {
                let state = requester_service.state.lock().await;
                requester_service
                    .android_upload_discovery
                    .with_capability(&requester_service, &state, host_peer, |_| Ok(()))
                    .is_ok()
            };
            if left && right {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let ce = pair.pair().root().join("owned-discovery-ce");
    let files = ce.join("files");
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&ce)
        .map_err(fail)?;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&files)
        .map_err(fail)?;
    let controller = pair
        .android_upload_test_runtime(0)?
        .android_upload_platform_review(
            &local.account_id,
            &"a".repeat(64),
            1,
            1,
            &"b".repeat(64),
            12345,
            &"c".repeat(64),
            &files,
        )
        .await?;
    let draft = "6".repeat(64);
    let (reviewed, observed) = actual_review(
        &host_service,
        &controller,
        &draft,
        &pair.pair().root().join("owned-direct-root"),
    )
    .await?;
    let endpoint = std::sync::Arc::new(NativeHostEndpoint::for_original(observed.owner.clone()));
    {
        let mut state = host_service.state.lock().await;
        let root = endpoint
            .roots(&observed.owner)?
            .publish(&host_service, &mut state, reviewed, &observed)
            .map_err(|_| "Actual direct root publication failed")?;
        require(root.published, "Original direct root not published")?;
        *host_service.android_upload_host.lock().unwrap() = Some(endpoint.clone());
    }
    let (offers, reply) = tokio::join!(
        requester.list_android_upload_only_offers(&local.device_id),
        async {
            let work = loop {
                if let Some(work) = endpoint.take_work(&observed.owner)? {
                    break work;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            let HostObservationWork::Discovery(query) = work else {
                return Err("Expected actual direct query".into());
            };
            let observation = CurrentRootObservation {
                owner: observed.owner.clone(),
                package: observed.package.clone(),
                signer: observed.signer.clone(),
                grant: observed.grant.clone(),
                root_identity: observed.root_identity.clone(),
            };
            let reply = {
                let state = host_service.state.lock().await;
                query.prepare(&host_service, &state, vec![(draft.clone(), observation)])?
            };
            reply.send(&host_service).await
        }
    );
    reply?;
    let offers = offers.map_err(fail)?;
    require(
        offers.len() == 1
            && offers[0].offer.scope.peer_device == remote.device_id
            && offers[0].offer.root_identity == observed.root_identity,
        "Direct selected offer mismatch",
    )?;
    let selected = &offers[0];
    let operation = SessionOperationId {
        namespace: hex::encode(rand::random::<[u8; 16]>()),
        sequence: 1,
    };
    let mut metadata = BTreeMap::from([(
        wire::OUTGOING_MARKER.into(),
        wire::OUTGOING_MARKER_VALUE.into(),
    )]);
    selected
        .offer
        .scope
        .profile
        .bind_metadata(&mut metadata)
        .map_err(fail)?;
    require(
        requester
            .open_session(
                Target::Device {
                    device_id: local.device_id.clone(),
                },
                upload::PROTOCOL,
                SessionTransport::ReliableStream,
                metadata,
            )
            .await
            .is_err(),
        "Generic marker Open admitted",
    )?;
    let session = requester
        .open_android_upload_only_selected(&selected.selection, operation.clone())
        .await
        .map_err(fail)?;
    require(
        session.status == SessionStatus::Requested
            && wire::is_dedicated_metadata(&session.metadata),
        "Original typed durable Open row changed",
    )?;
    let work = loop {
        if let Some(work) = endpoint.take_work(&observed.owner)? {
            break work;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    let HostObservationWork::Requested(request) = work else {
        return Err("Expected original Requested native work".into());
    };
    let admitted = {
        let mut state = host_service.state.lock().await;
        request
            .admit(&host_service, &mut state, &observed)
            .map_err(|_| "Original native request marker unavailable")?
    };
    require(
        admitted.root.original_draft() == draft,
        "Original dedicated root changed",
    )?;
    let original_session = endpoint.retain_session(&observed.owner, admitted)?;
    require(
        original_session.id() == session.id,
        "Retained native session changed",
    )?;

    // No broker lease/Open effect yet. Generic close/write and retry denied.
    require(
        requester.close_session(&session.id).await.is_err()
            && requester.session_write(&session.id, vec![1]).await.is_err(),
        "Generic marked close/write admitted",
    )?;
    require(
        requester
            .open_android_upload_only_selected(&selected.selection, operation.clone())
            .await
            .is_err(),
        "Original typed Open replay admitted",
    )?;
    require(
        requester
            .session_operation(operation.clone())
            .await
            .map_err(fail)?
            .as_ref()
            .is_some_and(|r| r.id == session.id),
        "Original durable operation status lost",
    )?;
    pair.replace_keyboard_test_transport().await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    require(
        endpoint.take_work(&observed.owner)?.is_none(),
        "Replacement transport replayed original typed Open",
    )?;
    require(
        requester
            .session_operation(operation.clone())
            .await
            .map_err(fail)?
            .as_ref()
            .is_some_and(|r| r.id == session.id),
        "Replacement transport changed original durable operation",
    )?;
    controller.close_admission();
    {
        let mut state = host_service.state.lock().await;
        let retired = endpoint
            .roots(&observed.owner)?
            .retire_original(&host_service, &mut state, &draft, &observed.owner)
            .map_err(|_| "Original typed root withdrawal failed")?;
        require(
            !retired.native_sessions_joined
                && retired.offer_withdrawn
                && retired.native_admission_stopped,
            "Unjoined exact original marker claimed closure",
        )?;
    }
    endpoint
        .stop_pending(&host_service, &observed.owner)
        .await?;
    require(
        original_session.fully_joined(),
        "Native never-admitted original did not join",
    )?;
    {
        let state = host_service.state.lock().await;
        let receipt = endpoint.roots(&observed.owner)?.withdrawal_status(
            &state,
            &draft,
            &observed.owner,
            &observed.grant,
            &observed.root_identity,
            &selected.offer.scope,
        )?;
        require(
            receipt.native_sessions_joined && receipt.offer_withdrawn,
            "Original local no-effect closure not settled",
        )?;
    }

    Ok(())
}

#[tokio::test]
#[ignore = "owned actual encrypted direct upload-only discovery, original durable Open and replacement no replay; no broker effect"]
async fn actual_direct_discovery_and_initial_open_no_replay() {
    let mut pair = OwnedMeshPair::new().expect("owned runtime pair");
    let result = {
        let task = exercise_direct_discovery(&mut pair);
        tokio::pin!(task);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task.as_mut().poll(cx)))
            {
                Ok(value) => value,
                Err(_) => {
                    std::task::Poll::Ready(Err("Owned direct discovery fixture panicked".into()))
                }
            }
        });
        tokio::time::timeout(Duration::from_secs(160), guarded).await
    };
    let cleanup = tokio::time::timeout(Duration::from_secs(75), pair.cleanup()).await;
    assert!(
        matches!(cleanup, Ok(Ok(()))),
        "Owned direct discovery cleanup failed"
    );
    assert!(
        matches!(result, Ok(Ok(()))),
        "Owned direct discovery failed: {result:?}"
    );
}

#[path = "android_upload_actor_effect_tests.rs"]
mod actor_effects;
