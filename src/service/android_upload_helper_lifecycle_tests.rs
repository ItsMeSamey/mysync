//! Actual retained production helper pipe and stale-original closure tests.
//! No file mutation. Each original uses real encrypted selected peer, actual
//! durable native Open, independent MIT broker lease and exact retirement ACK.
use super::*;

#[derive(Clone, Copy, Debug)]
enum Mode {
    ValidEof,
    StaleEof,
    CloseOutputLost,
    StaleClose,
}
impl Mode {
    fn stale(self) -> bool {
        matches!(self, Self::StaleEof | Self::StaleClose)
    }
    fn valid_eof(self) -> bool {
        matches!(self, Self::ValidEof)
    }
}
async fn exercise(pair: &mut OwnedMeshPair, mode: Mode, baseline: bool) -> Result<()> {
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
    let visitor = pair
        .pair()
        .client(1, wire::APP)
        .await?
        .pin_provider_generation()
        .await
        .map_err(fail)?;
    host.register_app("Owned actual helper closure", vec![upload::PROTOCOL.into()])
        .await
        .map_err(fail)?;
    let registration = host
        .app_registration_binding()
        .await
        .map_err(fail)?
        .ok_or("Owned original registration absent")?;
    loop {
        if visitor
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
    let ce = pair.pair().root().join("owned-helper-lifecycle-ce");
    let files = ce.join("files");
    private_dir(&ce)?;
    private_dir(&files)?;
    let controller = std::sync::Arc::new(
        pair.android_upload_test_runtime(0)?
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
            .await?,
    );
    let actor = AndroidUploadHostActor::bind(controller.clone()).await?;
    let run = async {
        let targets = controller.review_targets().await?;
        require(
            targets.len() == 1,
            "Owned lifecycle displayed roster changed",
        )?;
        let target = serde_json::to_value(&targets[0]).map_err(fail)?;
        let token = target["review_token"]
            .as_str()
            .ok_or("Owned original target token absent")?;
        let draft = hex::encode(rand::random::<[u8; 32]>());
        let profile = upload::UploadProfile::streaming_with_chunk_bytes(32768).map_err(fail)?;
        let scope = actor.prepare_review(&draft, token, profile).await?;
        let host_dir = pair.pair().root().join("owned-helper-lifecycle-broker");
        private_dir(&host_dir)?;
        let binary = PathBuf::from(
            std::env::var_os("CENTERAL_OWNED_MIT_BROKER").ok_or("Owned MIT broker absent")?,
        );
        let mut broker = ChildOwner::spawn(&binary, BROKER_SHA, &host_dir)?;
        let Incoming::Hello {
            grant,
            root_identity,
            profile: actual_profile,
        } = broker.settle().await?
        else {
            return Err("Owned lifecycle broker root absent".into());
        };
        require(
            actual_profile == scope.profile,
            "Owned lifecycle root profile changed",
        )?;
        let original = Observed {
            draft,
            grant,
            root: root_identity,
            scope,
        };
        let published = actor.finalize_review(original.actual()).await?;
        require(
            published["published"] == true,
            "Owned lifecycle root not actually published",
        )?;
        let runtime = pair.pair().root().join("owned-helper-lifecycle-runtime");
        private_dir(&runtime)?;
        private_dir(&runtime.join("centeral"))?;
        let mut endpoint = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(runtime.join("centeral/endpoint.json"))
            .map_err(fail)?;
        endpoint
            .write_all(&serde_json::to_vec(&remote.endpoint).map_err(fail)?)
            .and_then(|_| endpoint.sync_all())
            .map_err(fail)?;
        flush_dir(&runtime.join("centeral"))?;
        flush_dir(&runtime)?;
        let mut helper = HelperProcess::spawn(&runtime, false)?;
        helper.submit(
            json!({"kind":"discover","version":1,"device_id":local.device_id}),
            &[],
        )?;
        observation(&actor, &original, "discovery").await?;
        let offers = helper.settle().await?;
        require(
            offers.value["kind"] == "offers",
            "Owned lifecycle actual discovery failed",
        )?;
        let selected: Vec<wire::DiscoveredOffer> =
            serde_json::from_value(offers.value["offers"].clone()).map_err(fail)?;
        require(
            selected.len() == 1
                && selected[0].offer.scope == original.scope
                && selected[0].offer.root_identity == original.root,
            "Owned lifecycle original offer changed",
        )?;
        let prepared = helper
            .exchange(
                json!({"kind":"prepare","selection":selected[0].selection}),
                &[],
            )
            .await?;
        require(
            prepared.value["kind"] == "prepared"
                && prepared.value["intent"]["offer"]
                    == serde_json::to_value(&selected[0].offer).map_err(fail)?,
            "Owned lifecycle original Prepared changed",
        )?;
        let intent = prepared.value["intent"].clone();
        let operation: SessionOperationId =
            serde_json::from_value(intent["operation"].clone()).map_err(fail)?;
        require(
            operation.is_valid()
                && visitor
                    .session_operation(operation.clone())
                    .await
                    .map_err(fail)?
                    .is_none(),
            "Owned lifecycle native Open before durable intent",
        )?;
        let caller = pair.pair().root().join("owned-helper-lifecycle-intent");
        private_dir(&caller)?;
        let mut record = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(caller.join("prepared.frame"))
            .map_err(fail)?;
        record
            .write_all(&prepared.encoded)
            .and_then(|_| record.sync_all())
            .map_err(fail)?;
        flush_dir(&caller)?;
        helper.submit(json!({"kind":"open","operation":operation}), &[])?;
        observation(&actor, &original, "requested").await?;
        let requested = visitor
            .session_operation(operation.clone())
            .await
            .map_err(fail)?
            .ok_or("Owned lifecycle native operation absent")?;
        require(
            requested.status == SessionStatus::Requested,
            "Owned lifecycle premature Open",
        )?;
        let (cleanup_signal, cleanup_owner) = tokio::sync::oneshot::channel();
        let caller_task = async {
            let result: Result<()> = async {
                let opened = helper.settle().await?;
                require(
                    opened.value["kind"] == "opened",
                    "Owned lifecycle actual helper Open absent",
                )?;
                let binding = opened.value["binding"]
                    .as_str()
                    .ok_or("Owned lifecycle original binding absent")?;
                let route: Value = serde_json::from_str(binding).map_err(fail)?;
                let guard: OwnAccountFolderContext =
                    serde_json::from_value(route["guard"].clone()).map_err(fail)?;
                require(
                    guard.operation == operation
                        && guard.write
                            == visitor
                                .session_write_context(&requested.id)
                                .await
                                .map_err(fail)?,
                    "Owned lifecycle original actual native guarded route changed",
                )?;
                if mode.stale() {
                    pair.replace_keyboard_test_transport().await?;
                    let replacement = visitor.session_write_context(&requested.id).await;
                    require(
                        replacement.as_ref().map_or(true, |now| now != &guard.write),
                        "Owned lifecycle original guard did not become stale",
                    )?;
                }
                match mode {
                    Mode::CloseOutputLost => {
                        // Actual Close frame, but original output reader already
                        // closed. The helper must not reenter Close on EPIPE.
                        helper
                            .break_output_and_send(json!({"kind":"close"}))
                            .await?;
                    }
                    Mode::StaleClose => {
                        let closed = helper.exchange(json!({"kind":"close"}), &[]).await?;
                        require(
                            closed.value["kind"] == "closed"
                                && closed.value["binding"] == binding
                                && closed.value["local_closed"] == false
                                && closed.value["recovery_required"] == true,
                            "Owned stale original Close incorrectly reported success",
                        )?;
                        require(
                            helper.drain_output().await?.is_empty(),
                            "Owned stale Close appended second response",
                        )?;
                    }
                    Mode::ValidEof | Mode::StaleEof => {}
                }
                let status = helper.join_exit().await?;
                let should_succeed = baseline || mode.valid_eof();
                require(
                    status.success() == should_succeed,
                    "Owned helper actual exit status differs from known close semantics",
                )?;
                eprintln!(
                    "owned actual helper closure mode={mode:?} baseline={baseline} exit_success={}",
                    status.success()
                );
                Ok(())
            }
            .await;
            // Stale caller authority must not be refreshed. The test owner
            // explicitly retires only the original broker if still necessary.
            if mode.stale() || result.is_err() {
                let _ = cleanup_signal.send(());
            }
            result
        };
        let (host_result, caller_result) = tokio::join!(
            host_work_for_expected(
                &actor,
                &original,
                &ce,
                broker,
                &requested.id,
                &local.account_id,
                &host_service.persistent_forward_instance,
                Some(cleanup_owner),
                false
            ),
            caller_task,
        );
        host_result?;
        caller_result?;
        let status = visitor
            .session_operation(operation)
            .await
            .map_err(fail)?
            .ok_or("Owned lifecycle original terminal status absent")?;
        require(
            status.id == requested.id,
            "Owned lifecycle original operation replaced",
        )?;
        if !mode.stale() {
            require(
                status.status == SessionStatus::Closed,
                "Owned actual local Close not persisted",
            )?;
        }
        // No upload effect was submitted. Actual host owner already retired,
        // acknowledged exact receipt and joined independent broker.
        let withdrawal = actor
            .withdraw_review(
                &original.draft,
                &original.grant,
                &original.root,
                &original.scope,
            )
            .await?;
        let settled = actor
            .withdrawal_status(
                &original.draft,
                &original.grant,
                &original.root,
                &original.scope,
            )
            .await?;
        require(
            withdrawal == settled && settled["native_sessions_joined"] == true,
            "Owned lifecycle host original not fully joined",
        )?;
        actor.stop_admission().await?;
        let joined = actor.join_original_owner().await?;
        require(
            joined.admission_stopped
                && joined.native_workers_joined
                && joined.all_acks_settled
                && joined.endpoint_detached,
            "Owned lifecycle actor not fully detached",
        )?;
        Ok(())
    }
    .await;
    if run.is_err() {
        let _ = actor.stop_admission().await;
        let _ = actor.join_original_owner().await;
    }
    run
}
async fn run_case(mode: Mode) {
    let baseline = std::env::var("CENTERAL_OWNED_HELPER_EXPECT_BASELINE").as_deref() == Ok("1");
    let mut pair = OwnedMeshPair::new().expect("owned helper lifecycle pair");
    let result = {
        let task = exercise(&mut pair, mode, baseline);
        tokio::pin!(task);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task.as_mut().poll(cx)))
            {
                Ok(value) => value,
                Err(_) => std::task::Poll::Ready(Err("Owned helper lifecycle panicked".into())),
            }
        });
        tokio::time::timeout(Duration::from_secs(160), guarded).await
    };
    eprintln!("owned helper lifecycle result before cleanup: {result:?}");
    let cleanup = tokio::time::timeout(Duration::from_secs(75), pair.cleanup()).await;
    assert!(
        matches!(cleanup, Ok(Ok(()))),
        "Owned helper lifecycle runtime cleanup failed"
    );
    assert!(
        matches!(result, Ok(Ok(()))),
        "Owned helper actual lifecycle failed: {result:?}"
    );
}
#[tokio::test]
#[ignore = "owned actual valid guarded helper EOF and exact broker retirement"]
async fn actual_valid_eof() {
    run_case(Mode::ValidEof).await
}
#[tokio::test]
#[ignore = "owned actual stale guarded helper EOF old/fixed failure semantics"]
async fn actual_stale_eof() {
    run_case(Mode::StaleEof).await
}
#[tokio::test]
#[ignore = "owned actual Close output broken pipe old/fixed no reentry"]
async fn actual_close_output_lost() {
    run_case(Mode::CloseOutputLost).await
}
#[tokio::test]
#[ignore = "owned actual stale guarded Close one exact failed response and no trailing frame"]
async fn actual_stale_close() {
    run_case(Mode::StaleClose).await
}
