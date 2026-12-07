use super::*;
use crate::service::loopback_goodput::OwnedGoodputPair;
use centeral_sdk::{Client, live_folder::*};
use std::{future::Future, time::Duration};

const APP: &str = "owned.live-folder.test";
fn sdk<T>(value: centeral_sdk::Result<T>) -> Result<T> {
    value.map_err(|error| error.to_string())
}
fn require(value: bool, message: &str) -> Result<()> {
    if value { Ok(()) } else { Err(message.into()) }
}
fn listing() -> FolderReadOperation {
    FolderReadOperation::List {
        directory: ROOT_HANDLE.into(),
        cursor: None,
    }
}
fn page() -> FolderReadResult {
    FolderReadResult::Entries {
        entries: vec![FolderEntry {
            handle: "owned-item".into(),
            name: "Owned fixture.txt".into(),
            directory: false,
            size: Some(2),
        }],
        next_cursor: None,
    }
}
async fn incoming(
    host: &Client,
    visitor: &Client,
    destination: &str,
    device: &str,
) -> Result<String> {
    let session = sdk(visitor
        .open_session(
            Target::AccountDevice {
                public_key: destination.into(),
                device_id: device.into(),
            },
            PROTOCOL,
            SessionTransport::ReliableStream,
            BTreeMap::new(),
        )
        .await)?;
    loop {
        if host.session_peer(&session.id).await.is_ok() {
            return Ok(session.id);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
async fn accept(host: &Client, visitor: &Client, session: &str) -> Result<()> {
    sdk(host.accept_session(session).await)?;
    let mut after = 0;
    loop {
        for event in sdk(visitor
            .wait_events(after, 128, Duration::from_millis(250))
            .await)?
        {
            after = after.max(event.sequence);
            if matches!(event.event, Event::SessionChanged(ref row) if row.id == session && row.status == SessionStatus::Open)
            {
                sdk(visitor.session_peer(session).await)?;
                return Ok(());
            }
        }
    }
}
async fn settled(host: &Client, ticket: &str) -> Result<FolderReadTicket> {
    loop {
        let record = sdk(host.get_folder_read(ticket).await)?;
        if record.provider_outputs_settled {
            return Ok(record);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// Extends the same authenticated pair and original 120s exercise/60s cleanup.
// The two internal approvals below do not imply a multi-folder desktop UI.
async fn policy_exercise(
    service: &CenteralService,
    host: &Client,
    visitor: &Client,
    approved: &ApprovedExport,
    group: &str,
    remote: &str,
) -> Result<()> {
    use centeral_sdk::live_folder_policy::*;
    let target = FolderPolicyTarget {
        provider_instance: service.persistent_forward_instance.clone(),
        export_id: approved.id.clone(),
        export_revision: approved.revision,
    };
    let legacy = sdk(host.folder_policy(target.clone()).await)?;
    require(
        legacy.mode == FolderPolicyMode::LegacyReadOnly && legacy.revision == 0,
        "absent legacy policy was not readonly",
    )?;
    let mut wrong = target.clone();
    wrong.provider_instance = "replacement-provider".into();
    require(
        host.folder_policy(wrong).await.is_err(),
        "stale Provider accessed policy",
    )?;
    let mut missing = target.clone();
    missing.export_id = "never-approved".into();
    require(
        host.preview_folder_policy(FolderPolicyPreviewRequest {
            target: missing,
            policy: FolderPolicy {
                version: 1,
                ceiling: FolderRights::default(),
                grants: vec![],
            },
        })
        .await
        .is_err(),
        "target metadata created root approval",
    )?;
    let policy = FolderPolicy {
        version: 1,
        ceiling: FolderRights {
            read: true,
            write: true,
        },
        grants: vec![
            FolderGrant {
                principal: FolderPrincipal::Group {
                    group_id: group.into(),
                },
                rights: FolderRights {
                    read: true,
                    write: false,
                },
            },
            FolderGrant {
                principal: FolderPrincipal::Account {
                    account: remote.into(),
                },
                rights: FolderRights {
                    read: true,
                    write: true,
                },
            },
        ],
    };
    let preview = sdk(host
        .preview_folder_policy(FolderPolicyPreviewRequest {
            target: target.clone(),
            policy: policy.clone(),
        })
        .await)?;
    let audience = preview
        .audience
        .iter()
        .find(|row| row.account == remote)
        .ok_or("policy audience missing")?;
    require(
        audience.sources.len() == 2
            && audience.requested.write
            && !audience.resource_rights.write
            && audience.effective.read
            && !audience.effective.write
            && !preview.write_supported,
        "spectator or additive-source projection overstated Write",
    )?;
    require(
        visitor
            .update_folder_policy(preview.update.clone())
            .await
            .is_err(),
        "remote Provider mutated original policy",
    )?;
    let mut changed_audience = preview.update.clone();
    changed_audience.audience_fingerprint = "f".repeat(64);
    require(
        host.update_folder_policy(changed_audience).await.is_err(),
        "stale reviewed audience committed",
    )?;
    let mut wrong_root = preview.update.clone();
    wrong_root.scope.root_binding = "e".repeat(64);
    require(
        host.update_folder_policy(wrong_root).await.is_err(),
        "different root committed policy",
    )?;
    let update = preview.update;
    let explicit = sdk(host.update_folder_policy(update.clone()).await)?;
    require(
        explicit.revision == 1 && explicit.mode == FolderPolicyMode::Explicit,
        "policy update did not commit",
    )?;
    require(
        host.update_folder_policy(update).await.is_err(),
        "lost update response replayed a mutation",
    )?;
    require(
        sdk(host.folder_policy(target.clone()).await)? == explicit,
        "Get did not recover exact committed policy",
    )?;

    let mut other = approved.clone();
    other.id = "second-policy-root".into();
    other.root_identity = "independent-review-root".into();
    service.approve_folder_export(other.clone()).await?;
    let other_target = FolderPolicyTarget {
        export_id: other.id.clone(),
        ..target.clone()
    };
    let empty = FolderPolicy {
        version: 1,
        ceiling: FolderRights::default(),
        grants: vec![],
    };
    let other_review = sdk(host
        .preview_folder_policy(FolderPolicyPreviewRequest {
            target: other_target.clone(),
            policy: empty.clone(),
        })
        .await)?;
    let other_denied = sdk(host.update_folder_policy(other_review.update).await)?;
    require(
        other_denied
            .audience
            .iter()
            .all(|row| !row.effective.read && !row.effective.write),
        "explicit NoAccess inherited legacy rights",
    )?;
    require(
        sdk(host.folder_policy(target.clone()).await)? == explicit,
        "same ResourceKey coupled distinct approved roots",
    )?;

    let session = incoming(host, visitor, &approved.account, &approved.device).await?;
    accept(host, visitor, &session).await?;
    let ticket = sdk(host
        .begin_folder_read(&approved.id, approved.revision, &session, 1, listing())
        .await)?;
    let (_, cancellation) = service
        .claim_folder_adapter_ticket(approved, &ticket.id)
        .await?;
    let hook = Arc::new(CommitHook {
        reached: Notify::new(),
        release: Notify::new(),
    });
    *service
        .folder_reads
        .before_commit
        .lock()
        .map_err(|_| "policy hook lock")? = Some(hook.clone());
    let pending = service.folder_read_output(APP, ticket.id.clone(), 1, page());
    tokio::pin!(pending);
    tokio::select! {
        _ = &mut pending => return Err("policy output returned before reserved barrier".into()),
        _ = hook.reached.notified() => {},
    }
    let revoked = sdk(host
        .preview_folder_policy(FolderPolicyPreviewRequest {
            target: target.clone(),
            policy: empty,
        })
        .await)?;
    sdk(host.update_folder_policy(revoked.update).await)?;
    hook.release.notify_one();
    require(
        matches!(pending.await, Response::Error { .. }),
        "policy-revoked reserved output committed",
    )?;
    let denied = sdk(host.get_folder_read(&ticket.id).await)?;
    require(
        denied.admission == FolderReadAdmission::Closed
            && denied.outputs.is_empty()
            && denied.provider_outputs_settled,
        "policy revocation lost original output receipt",
    )?;
    require(
        *cancellation.borrow(),
        "policy revocation did not wake original adapter",
    )?;
    require(!sdk(visitor.poll_events(0, 512).await)?.iter().any(|event|
        matches!(&event.event, Event::SessionData { session_id, .. } if session_id == &session)), "policy-revoked bytes reached peer")?;
    sdk(host.close_folder_read(&ticket.id).await)?;
    sdk(host.close_session(&session).await)?;
    sdk(host
        .retire_folder_reads(&approved.id, approved.revision, &session, 1)
        .await)?;
    let restored = sdk(host
        .preview_folder_policy(FolderPolicyPreviewRequest {
            target: target.clone(),
            policy: policy.clone(),
        })
        .await)?;
    sdk(host.update_folder_policy(restored.update).await)?;
    super::folder_read_policy::verify_policy_storage(service, approved, remote).await?;
    require(
        host.begin_folder_read(&approved.id, approved.revision, &session, 2, listing())
            .await
            .is_err(),
        "new policy revived original session",
    )?;

    // Tombstone persistence/reapproval uses the second exact root only. Original
    // Get/cleanup remains separate from whether the read itself succeeded.
    service
        .stop_folder_export(APP, &other.id, other.revision)
        .await?;
    let mut replacement = other.clone();
    replacement.revision += 1;
    replacement.root_identity = "new-explicit-root-review".into();
    service
        .replace_folder_export(&other, replacement.clone())
        .await?;
    let replacement_target = FolderPolicyTarget {
        export_revision: replacement.revision,
        ..other_target
    };
    let changed = sdk(host.folder_policy(replacement_target.clone()).await)?;
    require(
        changed.mode == FolderPolicyMode::LifecycleChanged
            && changed.revision == 2
            && changed.policy.is_none()
            && changed
                .audience
                .iter()
                .all(|row| !row.effective.read && row.sources.is_empty()),
        "root reapproval revived legacy policy or presented another root's grants",
    )?;
    let reviewed = sdk(host
        .preview_folder_policy(FolderPolicyPreviewRequest {
            target: replacement_target,
            policy,
        })
        .await)?;
    sdk(host.update_folder_policy(reviewed.update).await)?;
    let cleanup_session = incoming(host, visitor, &approved.account, &approved.device).await?;
    accept(host, visitor, &cleanup_session).await?;
    let output = sdk(host
        .begin_folder_read(
            &replacement.id,
            replacement.revision,
            &cleanup_session,
            1,
            listing(),
        )
        .await)?;
    sdk(host.folder_read_output(&output.id, 1, page()).await)?;
    let retained = service
        .folder_reads
        .tables
        .lock()
        .map_err(|_| "cleanup fixture registry")?
        .tickets
        .get(&output.id)
        .cloned()
        .ok_or("cleanup fixture ticket")?;
    require(
        retained
            .mutable
            .lock()
            .map_err(|_| "cleanup fixture worker")?
            .worker
            .is_some(),
        "actual output sender was not retained",
    )?;
    // Only this clone's owned fixture persistence path is blocked. The actual
    // original registry, session and queued sender are shared; no real profile
    // or pair endpoint path is replaced and the live pair can persist normally.
    let failure_root = tempfile::tempdir().map_err(|error| error.to_string())?;
    let blocked = failure_root.path().join("not-a-directory");
    std::fs::write(&blocked, b"owned fixture").map_err(|error| error.to_string())?;
    let mut failed_persistence = service.clone();
    failed_persistence.base_path = blocked;
    let failed_close = failed_persistence
        .stop_and_join_folder_export(APP, &replacement.id, replacement.revision)
        .await;
    let joined_despite_error = retained
        .mutable
        .lock()
        .map_err(|_| "cleanup fixture worker")?
        .worker
        .is_none();
    require(
        failed_close.is_err() && joined_despite_error,
        "policy persistence debt skipped the original sender join",
    )?;
    require(
        sdk(host.get_folder_read(&output.id).await)?.provider_outputs_settled,
        "joined original sender outcome was hidden",
    )?;
    service
        .stop_and_join_folder_export(APP, &replacement.id, replacement.revision)
        .await?;
    sdk(host
        .retire_folder_reads(&replacement.id, replacement.revision, &cleanup_session, 1)
        .await)?;
    Ok(())
}

async fn exercise(pair: &mut OwnedGoodputPair) -> Result<()> {
    pair.setup().await?;
    let serving = pair.side(0)?;
    let remote = pair.side(1)?;
    let host = pair.client(0, APP).await?;
    let visitor = pair.client(1, APP).await?;
    let service = pair.service(0)?;
    sdk(host
        .register_app("Owned live folder", vec![PROTOCOL.into()])
        .await)?;
    sdk(visitor
        .register_app("Owned live folder", vec![PROTOCOL.into()])
        .await)?;
    let resource = sdk(host
        .register_resource(
            "folder",
            "Read-only scope",
            ResourceKind::KeyValue,
            BTreeMap::new(),
        )
        .await)?;
    let group = sdk(host.create_group("Owned read-only visitors").await)?;
    sdk(host
        .add_group_member(&group.id, &remote.account_id, GroupRole::Spectator)
        .await)?;
    sdk(host.share_resource(&group.id, "folder").await)?;
    let approved = ApprovedExport {
        id: "approved-root".into(),
        revision: 1,
        account: serving.account_id.clone(),
        device: serving.device_id.clone(),
        app: APP.into(),
        resource: resource.key.clone(),
        public_key: resource.public_key.clone(),
        root_identity: "fixture-no-filesystem".into(),
    };
    service.approve_folder_export(approved.clone()).await?;
    let mut wrong = approved.clone();
    wrong.public_key = "ab".repeat(32);
    require(
        service.approve_folder_export(wrong).await.is_err(),
        "different resource inherited approved root",
    )?;

    let first = incoming(&host, &visitor, &serving.account_id, &serving.device_id).await?;
    let unrelated = service
        .state
        .lock()
        .await
        .sessions
        .iter()
        .find(|row| row.id == first)
        .cloned()
        .ok_or("requested session missing")?;
    require(
        service
            .reject_folder_session(&approved, &unrelated)
            .await
            .is_err(),
        "export lease rejected an unrelated requested session",
    )?;
    require(
        service
            .state
            .lock()
            .await
            .sessions
            .iter()
            .find(|row| row.id == first)
            .is_some_and(|row| row.status == SessionStatus::Requested),
        "unrelated rejection changed the requested session",
    )?;
    // Real authenticated peer information exists, but Requested is not IO admission.
    require(
        host.begin_folder_read(&approved.id, 1, &first, 1, listing())
            .await
            .is_err(),
        "requested session admitted IO",
    )?;
    accept(&host, &visitor, &first).await?;
    require(
        host.session_write(&first, vec![1]).await.is_err(),
        "unclaimed hosted protocol accepted generic output",
    )?;
    let ticket = sdk(host
        .begin_folder_read(&approved.id, 1, &first, 1, listing())
        .await)?;
    service
        .claim_folder_adapter_ticket(&approved, &ticket.id)
        .await?;
    require(
        service
            .claim_folder_adapter_ticket(&approved, &ticket.id)
            .await
            .is_err(),
        "original adapter admission was replayed",
    )?;
    require(
        sdk(host
            .begin_folder_read(&approved.id, 1, &first, 1, listing())
            .await)?
        .id == ticket.id,
        "repeated Begin created another ticket",
    )?;
    require(
        host.begin_folder_read(
            &approved.id,
            1,
            &first,
            1,
            FolderReadOperation::Stat {
                item: "root".into(),
            },
        )
        .await
        .is_err(),
        "changed intent reused request ID",
    )?;
    let other = pair.client(0, "other.folder.app").await?;
    require(
        other.get_folder_read(&ticket.id).await.is_err(),
        "another app recovered ticket",
    )?;
    require(
        visitor.get_folder_read(&ticket.id).await.is_err(),
        "another Provider recovered ticket",
    )?;
    require(
        host.folder_read_output(&ticket.id, 2, page())
            .await
            .is_err(),
        "out of order output accepted",
    )?;
    require(
        host.retire_folder_reads(&approved.id, approved.revision, &first, 1)
            .await
            .is_err(),
        "active ticket was retired",
    )?;

    // Real capacity is reserved; pause the production method just before its
    // final state/owner/commit section and withdraw the actual group share.
    {
        let hook = Arc::new(CommitHook {
            reached: Notify::new(),
            release: Notify::new(),
        });
        *service
            .folder_reads
            .before_commit
            .lock()
            .map_err(|_| "hook lock")? = Some(hook.clone());
        let pending = service.folder_read_output(APP, ticket.id.clone(), 1, page());
        tokio::pin!(pending);
        tokio::select! {
            value = &mut pending => return Err(format!("output returned before reserved barrier: {value:?}")),
            _ = hook.reached.notified() => {},
        }
        sdk(host.unshare_resource(&group.id, "folder").await)?;
        hook.release.notify_one();
        require(
            matches!(pending.await, Response::Error { .. }),
            "withdrawn output was committed",
        )?;
    }
    let denied = sdk(host.get_folder_read(&ticket.id).await)?;
    require(
        denied.admission == FolderReadAdmission::Closed
            && denied.outputs.is_empty()
            && denied.provider_outputs_settled,
        "revoked unsent ticket lost exact state",
    )?;
    let old_events = sdk(visitor.poll_events(0, 512).await)?;
    require(!old_events.iter().any(|event| matches!(&event.event, Event::SessionData { session_id, .. } if session_id == &first)), "revoked reserved output reached remote")?;
    sdk(host.share_resource(&group.id, "folder").await)?;
    require(
        host.begin_folder_read(&approved.id, 1, &first, 2, listing())
            .await
            .is_err(),
        "restored grant revived invalidated session claim",
    )?;
    sdk(host.close_session(&first).await)?;
    require(
        host.session_peer(&first).await.is_ok(),
        "expected retained original peer identity disappeared",
    )?;
    require(
        host.get_folder_read(&ticket.id).await.is_ok(),
        "session close erased unacknowledged receipt",
    )?;
    let retired = sdk(host
        .retire_folder_reads(&approved.id, approved.revision, &first, 1)
        .await)?;
    require(
        sdk(host
            .retire_folder_reads(&approved.id, approved.revision, &first, 1)
            .await)?
            == retired,
        "lost retirement response could not recover",
    )?;
    require(
        host.get_folder_read(&ticket.id).await.is_err(),
        "acknowledged ticket was not reclaimed",
    )?;

    policy_exercise(
        &service,
        &host,
        &visitor,
        &approved,
        &group.id,
        &remote.account_id,
    )
    .await?;

    let session = incoming(&host, &visitor, &serving.account_id, &serving.device_id).await?;
    accept(&host, &visitor, &session).await?;
    let read = sdk(host
        .begin_folder_read(&approved.id, 1, &session, 10, listing())
        .await)?;
    let cancelled = sdk(host
        .begin_folder_read(
            &approved.id,
            1,
            &session,
            12,
            FolderReadOperation::Stat {
                item: "owned-item".into(),
            },
        )
        .await)?;
    require(
        host.begin_folder_read(&approved.id, 1, &session, 11, listing())
            .await
            .is_err(),
        "out of order admission reopened a gap",
    )?;
    require(
        host.retire_folder_reads(&approved.id, approved.revision, &session, 13)
            .await
            .is_err(),
        "retirement exceeded highest admitted request",
    )?;
    let before = sdk(visitor.poll_events(0, 512).await)?
        .last()
        .map_or(0, |event| event.sequence);
    // Drop the original admission response. Get recovers the same committed
    // sequence while the original Provider owns the actual queue/write waiter.
    let response = service
        .folder_read_output(APP, read.id.clone(), 1, page())
        .await;
    require(
        matches!(response, Response::FolderRead(_)),
        "real output did not commit",
    )?;
    drop(response);
    let receipt = settled(&host, &read.id).await?;
    require(
        receipt.completed
            && receipt.outputs.len() == 1
            && receipt.outputs[0].settlement == FolderOutputSettlement::Written
            && receipt.filesystem_workers == FolderFilesystemWorkers::NotObserved,
        "committed write receipt was not retained honestly",
    )?;
    require(
        host.folder_read_output(&read.id, 1, page()).await.is_err(),
        "committed output replay accepted",
    )?;
    require(
        host.session_write(&session, vec![1]).await.is_err(),
        "claimed hosted protocol accepted generic output",
    )?;
    let mut after = before;
    let mut decoder = FolderFrameDecoder::default();
    loop {
        let events = sdk(visitor
            .wait_events(after, 128, Duration::from_millis(250))
            .await)?;
        let mut found = false;
        for event in events {
            after = after.max(event.sequence);
            if let Event::SessionData {
                session_id,
                payload,
            } = event.event
                && session_id == session
            {
                let frames = sdk(decoder.push(&payload))?;
                for frame in frames {
                    require(
                        frame.request_id == 10 && frame.sequence == 1 && frame.result == page(),
                        "remote decoded output identity or bytes differ",
                    )?;
                    found = true;
                }
            }
        }
        if found {
            break;
        }
    }
    require(
        host.retire_folder_reads(&approved.id, approved.revision, &session, 12)
            .await
            .is_err(),
        "prefix retirement skipped active later ticket",
    )?;
    sdk(host.close_folder_read(&cancelled.id).await)?;
    sdk(host
        .retire_folder_reads(&approved.id, approved.revision, &session, 11)
        .await)?; // Explicitly retire unused gap too.
    require(
        host.begin_folder_read(&approved.id, 1, &session, 11, listing())
            .await
            .is_err(),
        "retired gap admitted late read",
    )?;
    sdk(host
        .retire_folder_reads(&approved.id, approved.revision, &session, 12)
        .await)?;
    require(
        host.get_folder_read(&read.id).await.is_err()
            && host.get_folder_read(&cancelled.id).await.is_err(),
        "acknowledged records still occupy capacity",
    )?;
    // Repeated legitimate short reads cannot consume the final failure slot.
    let short = sdk(host
        .begin_folder_read(
            &approved.id,
            1,
            &session,
            13,
            FolderReadOperation::ReadRange {
                item: "owned-item".into(),
                offset: 0,
                length: 100,
            },
        )
        .await)?;
    for offset in 0..(MAX_OUTPUTS as u64 - 1) {
        sdk(host
            .folder_read_output(
                &short.id,
                offset + 1,
                FolderReadResult::Chunk {
                    offset,
                    bytes: vec![7],
                    eof: false,
                },
            )
            .await)?;
        settled(&host, &short.id).await?;
    }
    require(
        host.folder_read_output(
            &short.id,
            MAX_OUTPUTS as u64,
            FolderReadResult::Chunk {
                offset: 32,
                bytes: vec![7],
                eof: false,
            },
        )
        .await
        .is_err(),
        "nonterminal last output consumed failure capacity",
    )?;
    let available = sdk(host.get_folder_read(&short.id).await)?;
    require(
        available.next_sequence == MAX_OUTPUTS as u64
            && available.admission == FolderReadAdmission::Open,
        "rejected last output changed original sequence",
    )?;
    sdk(host
        .folder_read_output(
            &short.id,
            MAX_OUTPUTS as u64,
            FolderReadResult::Failed {
                code: FolderReadFailure::Io,
            },
        )
        .await)?;
    require(
        settled(&host, &short.id).await?.completed,
        "terminal failure could not use retained slot",
    )?;
    sdk(host
        .retire_folder_reads(&approved.id, approved.revision, &session, 13)
        .await)?;
    let last = sdk(host
        .begin_folder_read(&approved.id, 1, &session, u64::MAX, listing())
        .await)?;
    require(
        host.begin_folder_read(&approved.id, 1, &session, 0, listing())
            .await
            .is_err(),
        "request sequence wrapped",
    )?;
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    linux_adapter_exercise(
        pair,
        &service,
        &host,
        &visitor,
        &resource,
        &serving.account_id,
        &serving.device_id,
    )
    .await?;
    // Original physical generation retirement wakes the exact ticket without
    // substituting another endpoint or depending on a state/polling callback.
    let network = service.network.as_ref().ok_or("fixture network missing")?;
    let peer = decode_public_key(&remote.device_id)?;
    let generation = network
        .connection_generation(&peer)
        .ok_or("fixture generation missing")?;
    network.disconnect_generation(peer, generation);
    require(
        sdk(host.get_folder_read(&last.id).await)?.admission == FolderReadAdmission::Closed,
        "generation retirement did not close original ticket",
    )?;
    sdk(host
        .retire_folder_reads(&approved.id, approved.revision, &session, u64::MAX)
        .await)?;
    require(
        host.begin_folder_read(&approved.id, 1, &session, u64::MAX, listing())
            .await
            .is_err(),
        "retired maximum request was replayed",
    )?;
    drop(host);
    drop(visitor);
    drop(service);
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    policy_restart_exercise(pair).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "owned encrypted-loopback folder authority/queue regression; coordinator dispatch only"]
async fn actual_folder_read_rechecks_reserved_output_and_retains_original_receipts() {
    let mut pair = OwnedGoodputPair::new().expect("retained pair fixture");
    let root = pair.root().to_path_buf();
    let exercise = {
        let future = exercise(&mut pair);
        tokio::pin!(future);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                future.as_mut().poll(cx)
            })) {
                Ok(value) => value,
                Err(_) => std::task::Poll::Ready(Err(
                    "folder fixture panicked; original owners retained".into(),
                )),
            }
        });
        tokio::time::timeout(Duration::from_secs(120), guarded).await
    };
    let cleanup = tokio::time::timeout(Duration::from_secs(60), pair.cleanup()).await;
    let remaining = pair.owned_remaining();
    let passed =
        matches!(exercise, Ok(Ok(()))) && matches!(cleanup, Ok(Ok(()))) && remaining.is_empty();
    let receipt = serde_json::json!({"passed":passed,"exercise":format!("{exercise:?}"),"cleanup":format!("{cleanup:?}"),
        "owned_remaining":remaining,"filesystem_adapter":cfg!(all(target_os="linux",feature="desktop")),"actual_runtime_retirement_guard":false,"remote_worker_join":false,"physical_lan":false});
    let saved = serde_json::to_vec_pretty(&receipt)
        .map_err(|error| error.to_string())
        .and_then(|bytes| {
            std::fs::write(root.join("live-folder-authority-result.json"), bytes)
                .map_err(|error| error.to_string())
        });
    if !matches!(cleanup, Ok(Ok(()))) || !remaining.is_empty() {
        std::mem::forget(pair);
    }
    assert!(
        passed && saved.is_ok(),
        "folder fixture {}: {receipt}; receipt write {saved:?}",
        root.display()
    );
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
async fn adapter_request(
    requester: &mut centeral_sdk::live_folder_request::FolderRequester,
    id: u64,
    operation: centeral_sdk::live_folder_request::RequestOperation,
) -> Result<Vec<FolderReadResult>> {
    // Each preceding result has been inspected by this fixture before it invokes
    // the next request. Receiving alone does not acknowledge unconsumed bytes.
    if id > 1 {
        sdk(requester.acknowledge(id - 1))?;
    }
    let (actual, results) = sdk(requester.request(operation, Duration::from_secs(120)).await)?;
    require(actual == id, "original requester sequence changed")?;
    Ok(results)
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
async fn linux_adapter_exercise(
    pair: &OwnedGoodputPair,
    service: &CenteralService,
    host: &Client,
    visitor: &Client,
    resource: &ResourceRecord,
    account: &str,
    device: &str,
) -> Result<()> {
    use centeral_sdk::live_folder_request::RequestOperation;
    use centeral_sdk::protocol::SessionOperationId;
    use sha2::{Digest, Sha256};
    let directory = pair.root().join("owned-live-folder-root");
    std::fs::create_dir(&directory).map_err(|error| error.to_string())?;
    let bytes = vec![0xab; MAX_CHUNK_BYTES + 1];
    std::fs::write(directory.join("Owned bytes.bin"), &bytes).map_err(|error| error.to_string())?;
    let mut stale_review = service
        .review_linux_folder(
            APP.into(),
            resource.key.clone(),
            resource.public_key.clone(),
            directory.clone(),
        )
        .await?;
    let reviewed = stale_review.ready().await?;
    let remote_account = pair.side(1)?.account_id;
    require(
        reviewed.audience.account == account
            && reviewed.audience.resource == resource.key
            && reviewed.audience.public_key == resource.public_key
            && reviewed
                .audience
                .connected_accounts
                .contains(&remote_account),
        "review did not disclose the actual original readable account scope",
    )?;
    let group = reviewed
        .audience
        .groups
        .iter()
        .find(|group| {
            group
                .members
                .iter()
                .any(|member| member.public_key == remote_account)
        })
        .ok_or("fixture reviewed readable group unavailable")?;
    let old_role = group
        .members
        .iter()
        .find(|member| member.public_key == remote_account)
        .ok_or("fixture reviewed member")?
        .role;
    let changed_role = if old_role == GroupRole::Spectator {
        GroupRole::Member
    } else {
        GroupRole::Spectator
    };
    sdk(host
        .set_group_role(&group.id, &remote_account, changed_role)
        .await)?;
    let rejected_review = stale_review.start_retained().await.is_err();
    let cancelled_review = stale_review.close().await;
    sdk(host
        .set_group_role(&group.id, &remote_account, old_role)
        .await)?;
    require(
        rejected_review
            && cancelled_review.is_closed()
            && stale_review.recover_stopped_export()?.is_none(),
        "changed audience admitted Start or unpublished review retained an export",
    )?;
    let mut review = service
        .review_linux_folder(
            APP.into(),
            resource.key.clone(),
            resource.public_key.clone(),
            directory.clone(),
        )
        .await?;
    let ready = review.ready().await?;
    require(
        ready.phase == crate::service::folder_read_linux::Phase::Ready,
        "actual retained root did not become reviewable",
    )?;
    use centeral_sdk::live_folder_policy::{
        FolderGrant, FolderPolicy, FolderPrincipal, FolderRights,
    };
    let selected_policy = FolderPolicy {
        version: 1,
        ceiling: FolderRights {
            read: true,
            write: false,
        },
        grants: vec![FolderGrant {
            principal: FolderPrincipal::Account {
                account: remote_account.clone(),
            },
            rights: FolderRights {
                read: true,
                write: false,
            },
        }],
    };
    let preview = review.preview_policy(selected_policy.clone()).await?;
    require(
        preview
            .audience
            .iter()
            .any(|row| row.account == remote_account && row.effective.read),
        "initial policy preview omitted selected reader",
    )?;
    let chosen = review.ready().await?;
    require(
        chosen.audience.policy_current
            && chosen.audience.policy_prospective
            && chosen
                .audience
                .policy
                .as_ref()
                .is_some_and(|value| value.revision == preview.update.expected_revision + 1),
        "initial Review did not show exact future policy",
    )?;
    let mut export = review.start().await?;
    require(
        export
            .projection()
            .await?
            .audience
            .policy
            .as_ref()
            .is_some_and(|value| value.policy.as_ref() == Some(&selected_policy)),
        "Start published before installing selected policy",
    )?;
    let original = export.projection().await?.context;
    let mut cursor = sdk(visitor.poll_events(0, 512).await)?
        .last()
        .map_or(0, |event| event.sequence);
    let operation = SessionOperationId {
        namespace: hex::encode(rand::random::<[u8; 16]>()),
        sequence: 1,
    };
    let metadata = BTreeMap::from([
        (
            "centeral.live_folder.export_id".into(),
            original.export_id.clone(),
        ),
        (
            "centeral.live_folder.export_revision".into(),
            original.revision.to_string(),
        ),
    ]);
    std::fs::write(
        pair.root().join("owned-folder-open-intent.json"),
        serde_json::to_vec(&operation).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    let opened = sdk(visitor
        .open_session_idempotent(
            operation,
            Target::AccountDevice {
                public_key: account.into(),
                device_id: device.into(),
            },
            PROTOCOL,
            SessionTransport::ReliableStream,
            metadata,
        )
        .await)?;
    let session = opened.id;
    let observed = 'opened: loop {
        for event in sdk(visitor
            .wait_events(cursor, 128, Duration::from_millis(250))
            .await)?
        {
            cursor = cursor.max(event.sequence);
            if let Event::SessionChanged(row) = &event.event
                && row.id == session
            {
                if row.status == SessionStatus::Open {
                    break 'opened event;
                }
                require(
                    !matches!(row.status, SessionStatus::Closed | SessionStatus::Rejected),
                    "normal host rejected approved session",
                )?;
            }
        }
    };
    let Event::SessionChanged(opened) = &observed.event else {
        return Err("actual Open event unavailable".into());
    };
    let peer = sdk(visitor.session_peer(&session).await)?;
    require(
        peer.account_public_key == account && peer.device_id == device && peer.initiated_by_local,
        "actual original requester peer differs",
    )?;
    let context = centeral_sdk::live_folder_request::RequestContext {
        registration: sdk(visitor.app_registration_binding().await)?
            .ok_or("actual registration unavailable")?,
        session: opened.clone(),
        peer,
        export_id: original.export_id.clone(),
        export_revision: original.revision,
    };
    let mut requester = sdk(centeral_sdk::live_folder_request::FolderRequester::adopt(
        pair.side(1)?.endpoint,
        context,
        observed,
    )
    .await)?;
    let listed = adapter_request(
        &mut requester,
        1,
        RequestOperation::Browse {
            operation: listing(),
        },
    )
    .await?;
    let [
        FolderReadResult::Entries {
            entries,
            next_cursor: None,
        },
    ] = listed.as_slice()
    else {
        return Err("actual root listing shape differs".into());
    };
    require(
        entries.len() == 1
            && entries[0].name == "Owned bytes.bin"
            && entries[0].size == Some(bytes.len() as u64),
        "actual root listing differs",
    )?;
    let item = entries[0].handle.clone();
    let read = adapter_request(
        &mut requester,
        2,
        RequestOperation::Browse {
            operation: FolderReadOperation::ReadRange {
                item: item.clone(),
                offset: 0,
                length: bytes.len() as u32,
            },
        },
    )
    .await?;
    let received = read
        .iter()
        .filter_map(|row| match row {
            FolderReadResult::Chunk { bytes, .. } => Some(bytes.as_slice()),
            _ => None,
        })
        .flatten()
        .copied()
        .collect::<Vec<_>>();
    require(
        received == bytes,
        "actual retained file bytes did not traverse the original peer session",
    )?;
    let opened = adapter_request(
        &mut requester,
        3,
        RequestOperation::OpenCopy { item: item.clone() },
    )
    .await?;
    let [FolderReadResult::CopyOpened { descriptor }] = opened.as_slice() else {
        return Err("copy descriptor unavailable".into());
    };
    let descriptor = descriptor.clone();
    let copied = adapter_request(
        &mut requester,
        4,
        RequestOperation::ReadCopy {
            token: descriptor.token.clone(),
            offset: 0,
            length: bytes.len() as u32,
        },
    )
    .await?;
    require(
        copied
            .iter()
            .filter_map(|row| match row {
                FolderReadResult::Chunk { bytes, .. } => Some(bytes.as_slice()),
                _ => None,
            })
            .flatten()
            .copied()
            .collect::<Vec<_>>()
            == bytes,
        "copy stream bytes differ",
    )?;
    let finished = adapter_request(
        &mut requester,
        5,
        RequestOperation::FinishCopy {
            token: descriptor.token.clone(),
        },
    )
    .await?;
    let [FolderReadResult::CopyComplete { completion }] = finished.as_slice() else {
        return Err("copy completion unavailable".into());
    };
    require(
        completion.matches(&descriptor)
            && completion.eof
            && completion.sha256 == hex::encode(Sha256::digest(&bytes)),
        "source digest/actual EOF did not match streamed bytes",
    )?;
    let closed = adapter_request(
        &mut requester,
        6,
        RequestOperation::CloseCopy {
            token: descriptor.token.clone(),
        },
    )
    .await?;
    require(
        matches!(closed.as_slice(), [FolderReadResult::CopyClosed { token }] if token == &descriptor.token),
        "exact copy did not close",
    )?;
    std::fs::write(directory.join("Owned bytes.bin"), b"changed local source")
        .map_err(|error| error.to_string())?;
    let changed = adapter_request(
        &mut requester,
        7,
        RequestOperation::Browse {
            operation: FolderReadOperation::Stat { item },
        },
    )
    .await?;
    require(
        matches!(
            changed.as_slice(),
            [FolderReadResult::Failed {
                code: FolderReadFailure::Changed
            }]
        ),
        "old item handle ignored an observed source edit",
    )?;
    let host_cleanup =
        crate::service::folder_read_linux::observe_host_session_retirement(&export, &session)?;
    sdk(requester.acknowledge(7))?;
    sdk(requester.acknowledge_and_close().await)?;
    loop {
        let acknowledged = service
            .folder_reads
            .tables
            .lock()
            .map_err(|_| "fixture folder registry")?
            .sessions
            .get(&session)
            .is_some_and(|claim| claim.retired == 7 && claim.terminal_observed);
        if acknowledged {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Provider terminal state precedes the host's local cleanup. Join that
    // exact admitted job before injecting the separate maintenance/Stop case.
    // The enclosing fixture deadline bounds this observation.
    host_cleanup.join().await?;
    // A known exact-session cleanup failure must not skip an already admitted
    // blocking maintenance worker, nor make a later explicit Stop unrecoverable.
    let before_cleanup = {
        let mut state = service.state.lock().await;
        let row = state
            .sessions
            .iter_mut()
            .find(|row| row.id == session)
            .ok_or("fixture open session")?;
        let saved = row.clone();
        row.protocol = "fixture.cleanup.identity.changed".into();
        saved
    };
    let first_close = crate::service::folder_read_linux::verify_maintenance_stop(&export).await;
    {
        let mut state = service.state.lock().await;
        *state
            .sessions
            .iter_mut()
            .find(|row| row.id == session)
            .ok_or("fixture original session")? = before_cleanup;
    }
    let first_close = first_close?;
    require(
        first_close.io_joined
            && !first_close.provider_outputs_settled
            && !first_close.errors.is_empty(),
        "known Provider cleanup failure hid original IO join or reported closure",
    )?;
    let closure = export.stop_and_join().await;
    require(
        closure.is_closed(),
        "actual root or Provider output remained owned",
    )?;
    require(
        !closure.errors.is_empty(),
        "exact cleanup retry discarded the original failure",
    )?;
    // Ordinary stopped-owner reuse survives both Cancel and a failed new root
    // selection; neither advances the approved epoch or discards old receipts.
    let mut cancelled_review = export.review_again(directory.clone()).await?;
    cancelled_review.ready().await?;
    require(
        cancelled_review.close().await.is_closed()
            && cancelled_review.recover_stopped_export()?.is_none(),
        "cancelled replacement did not restore the original stopped owner",
    )?;
    let mut failed_review = export.review_again(directory.join("missing-root")).await?;
    let failed_selection = failed_review.ready().await.is_err();
    let failed_closed = failed_review.close().await;
    require(
        failed_selection
            && failed_closed.is_closed()
            && failed_review.recover_stopped_export()?.is_none(),
        "failed selection consumed the only stopped-owner reuse capability",
    )?;
    let old = service
        .folder_reads
        .tables
        .lock()
        .map_err(|_| "fixture folder registry")?
        .exports
        .get(&original.export_id)
        .ok_or("fixture export")?
        .approved
        .clone();
    let mut next = old.clone();
    next.revision += 1;
    next.root_identity = "new-reviewed-root".into();
    // This synthetic current-row mutation checks the actual atomic replacement
    // predicate; it is not claimed as a reproduced network prune/replay episode.
    let saved = {
        let mut state = service.state.lock().await;
        let row = state
            .sessions
            .iter_mut()
            .find(|row| row.id == session)
            .ok_or("fixture closed session")?;
        let saved = row.clone();
        row.status = SessionStatus::Requested;
        saved
    };
    require(
        service
            .replace_folder_export(&old, next.clone())
            .await
            .is_err(),
        "historical Closed admitted a current Requested epoch",
    )?;
    {
        let mut state = service.state.lock().await;
        let row = state
            .sessions
            .iter_mut()
            .find(|row| row.id == session)
            .ok_or("fixture closed session")?;
        *row = saved.clone();
        row.protocol = "different.original.identity".into();
    }
    require(
        service.replace_folder_export(&old, next).await.is_err(),
        "different current identity inherited terminal proof",
    )?;
    {
        let mut state = service.state.lock().await;
        *state
            .sessions
            .iter_mut()
            .find(|row| row.id == session)
            .ok_or("fixture closed session")? = saved;
    }
    // Reuse exceeds the fixed approval-slot count without allocating a new slot,
    // while each original IO owner and sender has genuinely joined first.
    for _ in 0..=MAX_EXPORTS {
        let review = export.review_again(directory.clone()).await?;
        review.ready().await?;
        export = review.start().await?;
        require(
            export.projection().await?.context.export_id == original.export_id,
            "restart allocated another export slot",
        )?;
        require(
            export.stop_and_join().await.is_closed(),
            "restarted original root did not close",
        )?;
    }
    require(
        matches!(service.retire_folder_reads(APP, &original.export_id, original.revision, &session, 7).await,
        Response::Error { code, .. } if code == "folder_epoch_retired"),
        "old lost retirement response did not report the retired epoch",
    )?;
    require(
        host.begin_folder_read(
            &original.export_id,
            original.revision,
            &session,
            8,
            listing(),
        )
        .await
        .is_err(),
        "old approval revision was readmitted",
    )?;
    upload_exercise(
        pair,
        service,
        (host, visitor),
        &mut export,
        &directory,
        &group.id,
        &remote_account,
    )
    .await?;
    Ok(())
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
async fn policy_restart_exercise(pair: &mut OwnedGoodputPair) -> Result<()> {
    use centeral_sdk::live_folder_policy::*;
    use std::sync::atomic::AtomicBool;
    let path = pair.root().join("owned-live-folder-root");
    let unpublished_path = pair.root().join("unpublished-policy-root");
    std::fs::create_dir(&unpublished_path).map_err(|error| error.to_string())?;
    let empty = FolderPolicy {
        version: 1,
        ceiling: FolderRights::default(),
        grants: vec![],
    };
    let remote = pair.side(1)?.account_id;
    let selected_read = FolderPolicy {
        version: 1,
        ceiling: FolderRights {
            read: true,
            write: false,
        },
        grants: vec![FolderGrant {
            principal: FolderPrincipal::Account {
                account: remote.clone(),
            },
            rights: FolderRights {
                read: true,
                write: false,
            },
        }],
    };
    let (resource, unpublished, old_instance, unpublished_id, proof_available) = {
        let service = pair.service(0)?;
        let host = pair.client(0, APP).await?;
        let resource = service
            .state
            .lock()
            .await
            .resources
            .iter()
            .find(|row| row.key.app_id == APP && row.key.resource_id == "folder")
            .cloned()
            .ok_or("saved resource missing")?;
        let unpublished = sdk(host
            .register_resource(
                "unpublished-policy",
                "Unpublished policy fixture",
                ResourceKind::KeyValue,
                BTreeMap::new(),
            )
            .await)?;
        let root = crate::service::folder_read_linux_io::Root::open(
            &unpublished_path,
            &AtomicBool::new(false),
        )?;
        let durable = root.summary().policy_identity;
        let approved = ApprovedExport {
            id: "never-advertised-policy-root".into(),
            revision: 1,
            account: pair.side(0)?.account_id,
            device: pair.side(0)?.device_id,
            app: APP.into(),
            resource: unpublished.key.clone(),
            public_key: unpublished.public_key.clone(),
            root_identity: "first-retained-unpublished-root".into(),
        };
        let preview = {
            let state = service.state.lock().await;
            super::folder_read_policy::preview_owned(
                &state,
                &service.persistent_forward_instance,
                &approved,
                durable.as_deref(),
                empty.clone(),
            )?
        };
        // Actual retained root and original approved owner, deliberately no
        // publish call: this checks the missing-advertisement/new-ID boundary.
        service
            .approve_folder_export_with_policy(
                approved.clone(),
                durable.clone(),
                Some(preview.update),
                |_| Ok(()),
            )
            .await?;
        service
            .stop_and_join_folder_export(APP, &approved.id, approved.revision)
            .await?;
        require(
            !service
                .state
                .lock()
                .await
                .folder_advertisements
                .contains_key(&resource_entity_id(&unpublished.key)),
            "unpublished policy unexpectedly advertised",
        )?;
        drop(root);
        (
            resource,
            unpublished,
            service.persistent_forward_instance.clone(),
            approved.id,
            durable.is_some(),
        )
    };
    // Reuse the existing retained fixture's real shutdown/reopen path. No new
    // runner, timeout, transport, synthetic Provider instance or discarded owner.
    pair.cleanup().await?;
    require(
        pair.owned_remaining().is_empty(),
        "original Provider owners did not join before restart",
    )?;
    pair.reopen_configuration(false).await?;
    require(
        pair.configuration_is_offline(),
        "persistence restart unexpectedly created peer transport",
    )?;
    {
        let service = pair.service(0)?;
        let host = pair.client(0, APP).await?;
        require(
            service.persistent_forward_instance != old_instance,
            "actual reopened Provider reused old call identity",
        )?;
        let mut review = service
            .review_linux_folder(
                APP.into(),
                resource.key.clone(),
                resource.public_key.clone(),
                path.clone(),
            )
            .await?;
        let ready = review.ready().await?;
        let stable =
            crate::service::folder_read_linux_io::Root::open(&path, &AtomicBool::new(false))?
                .summary()
                .policy_identity
                .is_some();
        let prospective = ready
            .audience
            .policy
            .as_ref()
            .ok_or("restart policy unavailable")?;
        if stable {
            require(
                prospective.policy.as_ref() == Some(&selected_read)
                    && prospective
                        .audience
                        .iter()
                        .any(|row| row.account == remote && row.effective.read),
                "same retained folder lost saved Read on actual restart",
            )?;
        } else {
            require(
                prospective.mode == FolderPolicyMode::LifecycleChanged
                    && prospective.audience.iter().all(|row| !row.effective.read),
                "missing root proof guessed continuity",
            )?;
            review.preview_policy(selected_read.clone()).await?; // explicit normal rebind, not an automatic fallback
        }
        let export = review.start().await?;
        // Ordinary Provider work may hold this mutex while the new export is
        // observed. The original snapshot must wait, then validate fresh state.
        let actual = {
            let held = service.state.lock().await;
            let snapshot = export.projection();
            tokio::pin!(snapshot);
            let waiting = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(matches!(
                    snapshot.as_mut().poll(cx),
                    std::task::Poll::Pending
                ))
            })
            .await;
            drop(held);
            require(
                waiting,
                "contended authoritative snapshot returned unavailable instead of waiting",
            )?;
            snapshot.await?
        }
        .audience
        .policy
        .ok_or("started policy unavailable")?;
        let mut stale = actual.scope.target.clone();
        stale.provider_instance = old_instance.clone();
        require(
            host.folder_policy(stale.clone()).await.is_err(),
            "old Provider policy target survived actual restart",
        )?;
        let mut stale_update = sdk(host
            .preview_folder_policy(FolderPolicyPreviewRequest {
                target: actual.scope.target.clone(),
                policy: empty.clone(),
            })
            .await)?
        .update;
        stale_update.scope.target = stale;
        require(
            host.update_folder_policy(stale_update).await.is_err(),
            "old Provider update changed fresh approval",
        )?;
        let changed = sdk(host
            .preview_folder_policy(FolderPolicyPreviewRequest {
                target: actual.scope.target.clone(),
                policy: empty.clone(),
            })
            .await)?;
        sdk(host.update_folder_policy(changed.update).await)?;
        require(
            export
                .projection()
                .await?
                .audience
                .policy
                .as_ref()
                .is_some_and(|value| value.audience.iter().all(|row| !row.effective.read)),
            "live projection retained stale effective Read",
        )?;
        require(
            export.stop_and_join().await.is_closed(),
            "reopened original folder failed Stop",
        )?;
        let different_path = pair.root().join("different-policy-root");
        std::fs::create_dir(&different_path).map_err(|error| error.to_string())?;
        let mut export = export;
        let different = export.review_again(different_path).await?;
        let different_view = different.ready().await?;
        require(
            different_view
                .audience
                .policy
                .as_ref()
                .is_some_and(|value| {
                    value.mode == FolderPolicyMode::LifecycleChanged
                        && value.policy.is_none()
                        && value
                            .audience
                            .iter()
                            .all(|row| !row.effective.read && row.sources.is_empty())
                }),
            "changed physical root inherited saved access or another root's policy",
        )?;
        require(
            different.close().await.is_closed(),
            "different-root cancelled review remained owned",
        )?;

        let mut unpublished_review = service
            .review_linux_folder(
                APP.into(),
                unpublished.key.clone(),
                unpublished.public_key.clone(),
                unpublished_path.clone(),
            )
            .await?;
        let unpublished_view = unpublished_review.ready().await?;
        require(
            unpublished_view.context.export_id != unpublished_id,
            "unpublished fixture did not exercise fresh export ID",
        )?;
        let policy = unpublished_view
            .audience
            .policy
            .as_ref()
            .ok_or("unpublished policy unavailable")?;
        require(
            policy.audience.iter().all(|row| !row.effective.read)
                && policy.mode != FolderPolicyMode::LegacyReadOnly,
            "unpublished NoAccess fell back to legacy after fresh export ID",
        )?;
        if proof_available {
            require(
                policy.policy.as_ref() == Some(&empty),
                "unpublished saved NoAccess configuration lost",
            )?;
        } else {
            unpublished_review.preview_policy(empty.clone()).await?;
        }
        let unpublished_export = unpublished_review.start().await?;
        require(
            unpublished_export
                .projection()
                .await?
                .audience
                .policy
                .as_ref()
                .is_some_and(|value| value.audience.iter().all(|row| !row.effective.read)),
            "unpublished NoAccess changed during Start",
        )?;
        require(
            unpublished_export.stop_and_join().await.is_closed(),
            "unpublished original export failed Stop",
        )?;
    }
    pair.cleanup().await?;
    require(
        pair.owned_remaining().is_empty(),
        "second original Provider owners did not join",
    )?;
    pair.reopen_configuration(false).await?;
    {
        let service = pair.service(0)?;
        let mut review = service
            .review_linux_folder(
                APP.into(),
                resource.key.clone(),
                resource.public_key.clone(),
                path,
            )
            .await?;
        let ready = review.ready().await?;
        let policy = ready
            .audience
            .policy
            .as_ref()
            .ok_or("saved NoAccess unavailable")?;
        require(
            policy.audience.iter().all(|row| !row.effective.read)
                && policy.mode != FolderPolicyMode::LegacyReadOnly,
            "explicit NoAccess revived legacy reads on actual second restart",
        )?;
        if policy.mode == FolderPolicyMode::LifecycleChanged {
            review.preview_policy(empty).await?;
        }
        let export = review.start().await?;
        require(
            export
                .projection()
                .await?
                .audience
                .policy
                .as_ref()
                .is_some_and(|value| value.audience.iter().all(|row| !row.effective.read)),
            "NoAccess reapproval silently granted Read",
        )?;
        require(
            export.stop_and_join().await.is_closed(),
            "final original folder remained owned",
        )?;
    }
    // The existing outer fixture retains/joins the final reopened Provider pair.
    Ok(())
}

// Same owned encrypted pair, actual host pump, original exercise/cleanup limits.
// The existing reserved-output barrier cancels only the requester future while
// the actual host operation/output job remains retained. No process-restart
// remote resume or physical-network throughput claim follows from this pair.
#[cfg(all(target_os = "linux", feature = "desktop"))]
async fn upload_open(
    pair: &OwnedGoodputPair,
    visitor: &Client,
    context: &crate::service::LinuxFolderContext,
    accepted: bool,
) -> Result<Option<centeral_sdk::live_folder_upload::UploadRequester>> {
    use centeral_sdk::live_folder_upload as upload;
    let mut cursor = sdk(visitor.poll_events(0, 512).await)?
        .last()
        .map_or(0, |event| event.sequence);
    let requested = sdk(visitor
        .open_session(
            Target::AccountDevice {
                public_key: context.account.clone(),
                device_id: context.device.clone(),
            },
            upload::PROTOCOL,
            SessionTransport::ReliableStream,
            BTreeMap::from([
                (
                    "centeral.live_folder.export_id".into(),
                    context.export_id.clone(),
                ),
                (
                    "centeral.live_folder.export_revision".into(),
                    context.revision.to_string(),
                ),
            ]),
        )
        .await)?;
    let observed = loop {
        let mut found = None;
        for event in sdk(visitor
            .wait_events(cursor, 128, Duration::from_millis(250))
            .await)?
        {
            cursor = cursor.max(event.sequence);
            if let Event::SessionChanged(row) = &event.event
                && row.id == requested.id
            {
                if matches!(row.status, SessionStatus::Closed | SessionStatus::Rejected) {
                    require(!accepted, "fresh upload host rejected authorized session")?;
                    return Ok(None);
                }
                if row.status == SessionStatus::Open {
                    require(accepted, "readonly approval silently enabled uploads")?;
                    found = Some(event);
                    break;
                }
            }
        }
        if let Some(event) = found {
            break event;
        }
    };
    let Event::SessionChanged(session) = &observed.event else {
        return Err("upload Open event unavailable".into());
    };
    let binding = upload::Context {
        registration: sdk(visitor.app_registration_binding().await)?
            .ok_or("upload registration")?,
        session: session.clone(),
        peer: sdk(visitor.session_peer(&requested.id).await)?,
        export_id: context.export_id.clone(),
        export_revision: context.revision,
    };
    sdk(upload::UploadRequester::adopt(pair.side(1)?.endpoint, binding, observed).await).map(Some)
}
#[cfg(all(target_os = "linux", feature = "desktop"))]
async fn upload_state(
    requester: &mut centeral_sdk::live_folder_upload::UploadRequester,
    command: centeral_sdk::live_folder_upload::Command,
) -> Result<centeral_sdk::live_folder_upload::Receipt> {
    let response = sdk(requester.request(command, Duration::from_secs(120)).await)?;
    match response.reply {
        centeral_sdk::live_folder_upload::Reply::State { receipt } => Ok(receipt),
        _ => Err("original upload receipt unavailable".into()),
    }
}
#[cfg(all(target_os = "linux", feature = "desktop"))]
async fn interrupt_upload_reply(
    service: &CenteralService,
    requester: &mut centeral_sdk::live_folder_upload::UploadRequester,
    command: centeral_sdk::live_folder_upload::Command,
) -> Result<u64> {
    let hook = Arc::new(CommitHook {
        reached: Notify::new(),
        release: Notify::new(),
    });
    *service
        .folder_reads
        .before_commit
        .lock()
        .map_err(|_| "upload output hook")? = Some(hook.clone());
    {
        let pending = requester.request(command, Duration::from_secs(120));
        tokio::pin!(pending);
        tokio::select! {
            _=&mut pending=>return Err("upload reply completed before original reserved barrier".into()),
            _=hook.reached.notified()=>{},
        }
        // Dropping this client waiter cannot drop the host's registered Job or
        // undo its completed disk operation. The requester retains uncertainty.
    }
    let operation = requester.uncertain_operation();
    hook.release.notify_one();
    operation.ok_or("cancelled upload waiter lost original operation identity".into())
}
#[cfg(all(target_os = "linux", feature = "desktop"))]
async fn upload_exercise(
    pair: &OwnedGoodputPair,
    service: &CenteralService,
    clients: (&Client, &Client),
    export: &mut crate::service::LinuxFolderExport,
    directory: &std::path::Path,
    group: &str,
    remote: &str,
) -> Result<()> {
    let (host, visitor) = clients;
    use centeral_sdk::{live_folder_policy::*, live_folder_upload as upload};
    use sha2::{Digest, Sha256};
    sdk(host
        .register_app(
            "Owned live folder",
            vec![PROTOCOL.into(), upload::PROTOCOL.into()],
        )
        .await)?;
    sdk(visitor
        .register_app(
            "Owned live folder",
            vec![PROTOCOL.into(), upload::PROTOCOL.into()],
        )
        .await)?;
    let policy = FolderPolicy {
        version: 1,
        ceiling: FolderRights {
            read: true,
            write: true,
        },
        grants: vec![FolderGrant {
            principal: FolderPrincipal::Account {
                account: remote.into(),
            },
            rights: FolderRights {
                read: true,
                write: true,
            },
        }],
    };
    // A saved Write request and a real ordinary READ root approval are insufficient.
    let mut readonly = export.review_again(directory.to_path_buf()).await?;
    readonly.ready().await?;
    readonly.preview_policy(policy.clone()).await?;
    *export = readonly.start().await?;
    require(
        export.new_file_upload_audience().await?.is_none(),
        "saved Write became a displayed upload capability",
    )?;
    let original = export.projection().await?.context;
    upload_open(pair, visitor, &original, false).await?;
    require(
        export.stop_and_join().await.is_closed(),
        "readonly upload refusal retained cleanup",
    )?;
    // Spectator resource rights remain insufficient even after fresh local consent.
    let mut spectator = export.review_again(directory.to_path_buf()).await?;
    spectator.ready().await?;
    let spectator_upload = spectator.prepare_new_file_uploads(policy.clone()).await?;
    require(
        spectator_upload.audience.prospective
            && spectator_upload
                .audience
                .accounts
                .iter()
                .any(|row| row.account == remote && !row.can_add_new_files),
        "Spectator was shown effective additions",
    )?;
    require(
        !spectator_upload.audience.policy.write_supported
            && spectator_upload
                .audience
                .policy
                .audience
                .iter()
                .all(|row| !row.effective.write),
        "additions projection altered readonly policy",
    )?;
    *export = spectator.start().await?;
    upload_open(pair, visitor, &export.projection().await?.context, false).await?;
    require(
        export.stop_and_join().await.is_closed(),
        "spectator upload refusal retained cleanup",
    )?;
    let mut invalidated = export.review_again(directory.to_path_buf()).await?;
    invalidated.ready().await?;
    invalidated.prepare_new_file_uploads(policy.clone()).await?;
    let mut changed = policy.clone();
    changed.ceiling.write = false;
    invalidated.preview_policy(changed).await?;
    require(
        invalidated.start_retained().await.is_err(),
        "Start consumed a different policy than explicit additions consent",
    )?;
    require(
        invalidated.close().await.is_closed() && invalidated.recover_stopped_export()?.is_none(),
        "invalidated additions Start committed an export or lost original cleanup",
    )?;
    require(
        invalidated.stop_handle().upload_cleanup()?.staging_retired,
        "invalidated additions review left unobserved staging cleanup",
    )?;
    drop(invalidated);
    sdk(host.set_group_role(group, remote, GroupRole::Member).await)?;
    let mut reviewed = export.review_again(directory.to_path_buf()).await?;
    reviewed.ready().await?;
    let capability = reviewed.prepare_new_file_uploads(policy.clone()).await?;
    require(
        capability.new_file_only && capability.max_file_bytes == upload::MAX_FILE_BYTES,
        "fresh root addition capability differs",
    )?;
    require(
        capability
            .audience
            .accounts
            .iter()
            .any(|row| row.account == remote && row.can_add_new_files)
            && reviewed.new_file_upload_review().await?.as_ref() == Some(&capability),
        "Member additions review did not bind its actual current snapshot",
    )?;
    let mut changed = policy.clone();
    changed.ceiling.write = false;
    reviewed.preview_policy(changed).await?;
    require(
        reviewed.new_file_upload_review().await.is_err(),
        "changed policy retained prepared additions confirmation",
    )?;
    reviewed.preview_policy(policy.clone()).await?;
    require(
        reviewed.new_file_upload_review().await?.as_ref() == Some(&capability),
        "exact original prepared policy did not reconcile",
    )?;
    *export = reviewed.start().await?;
    let active_upload = export
        .new_file_upload_audience()
        .await?
        .ok_or("active additions audience missing")?;
    require(
        !active_upload.prospective
            && active_upload.policy == capability.audience.policy
            && active_upload.accounts == capability.audience.accounts,
        "published additions differ from exact prepared review",
    )?;
    let context = export.projection().await?.context;
    let mut requester = upload_open(pair, visitor, &context, true)
        .await?
        .ok_or("actual upload requester")?;
    let capability = sdk(requester
        .request(upload::Command::Capabilities, Duration::from_secs(120))
        .await)?;
    require(
        matches!(
            capability.reply,
            upload::Reply::Capabilities {
                new_file_only: true,
                ..
            }
        ),
        "normal API did not disclose additions-only capability",
    )?;
    let listed = sdk(requester
        .request(
            upload::Command::List {
                parent: ROOT_HANDLE.into(),
                cursor: None,
            },
            Duration::from_secs(120),
        )
        .await)?;
    let upload::Reply::Directory {
        page: FolderReadResult::Entries { entries, .. },
    } = listed.reply
    else {
        return Err("upload directory unavailable".into());
    };
    require(
        entries
            .iter()
            .all(|entry| !entry.name.starts_with(".centeral-folder-upload-")),
        "private upload staging escaped directory listing",
    )?;
    let bytes = vec![0xd7; MAX_CHUNK_BYTES + 1];
    let intent = upload::Intent {
        parent: ROOT_HANDLE.into(),
        name: "Added by remote.bin".into(),
        size: bytes.len() as u64,
        sha256: hex::encode(Sha256::digest(&bytes)),
    };
    let refused = upload::Intent {
        parent: "never-issued-directory".into(),
        name: "Not admitted.bin".into(),
        size: 0,
        sha256: hex::encode(Sha256::digest([])),
    };
    let no_io = interrupt_upload_reply(
        service,
        &mut requester,
        upload::Command::Begin { intent: refused },
    )
    .await?;
    let refused = sdk(requester
        .request(
            upload::Command::Get { operation: no_io },
            Duration::from_secs(120),
        )
        .await)?;
    require(
        matches!(refused.reply,upload::Reply::NotAdmitted{operation,..} if operation==no_io)
            && requester.uncertain_operation().is_none(),
        "lost pre-admission refusal did not recover without staging",
    )?;
    let operation = interrupt_upload_reply(
        service,
        &mut requester,
        upload::Command::Begin {
            intent: intent.clone(),
        },
    )
    .await?;
    require(
        requester
            .request(
                upload::Command::Begin {
                    intent: intent.clone(),
                },
                Duration::from_secs(120),
            )
            .await
            .is_err(),
        "unknown Begin permitted another mutation",
    )?;
    let begun = upload_state(&mut requester, upload::Command::Get { operation }).await?;
    require(
        begun.intent == intent,
        "unknown Begin recovered a different original destination",
    )?;
    upload_state(
        &mut requester,
        upload::Command::Chunk {
            operation: begun.operation,
            offset: 0,
            bytes: bytes[..MAX_CHUNK_BYTES].to_vec(),
        },
    )
    .await?;
    upload_state(
        &mut requester,
        upload::Command::Chunk {
            operation: begun.operation,
            offset: MAX_CHUNK_BYTES as u64,
            bytes: bytes[MAX_CHUNK_BYTES..].to_vec(),
        },
    )
    .await?;
    let operation = interrupt_upload_reply(
        service,
        &mut requester,
        upload::Command::Commit {
            operation: begun.operation,
        },
    )
    .await?;
    let committed = upload_state(&mut requester, upload::Command::Get { operation }).await?;
    require(
        committed.phase == upload::Phase::Committed
            && committed.bytes == bytes.len() as u64
            && committed.sha256 == intent.sha256
            && std::fs::read(directory.join(&intent.name)).map_err(|error| error.to_string())?
                == bytes,
        "cancelled commit waiter lost exclusive publication receipt or bytes",
    )?;
    interrupt_upload_reply(
        service,
        &mut requester,
        upload::Command::Forget {
            receipt: committed.clone(),
        },
    )
    .await?;
    let again = sdk(requester
        .request(
            upload::Command::Forget { receipt: committed },
            Duration::from_secs(120),
        )
        .await)?;
    require(
        matches!(again.reply,upload::Reply::Forgotten{operation} if operation==begun.operation),
        "lost acknowledgement response erased original watermark",
    )?;
    let preserved =
        std::fs::read(directory.join("Owned bytes.bin")).map_err(|error| error.to_string())?;
    let conflict_intent = upload::Intent {
        parent: ROOT_HANDLE.into(),
        name: "Owned bytes.bin".into(),
        size: 1,
        sha256: hex::encode(Sha256::digest([7])),
    };
    let begun = upload_state(
        &mut requester,
        upload::Command::Begin {
            intent: conflict_intent,
        },
    )
    .await?;
    upload_state(
        &mut requester,
        upload::Command::Chunk {
            operation: begun.operation,
            offset: 0,
            bytes: vec![7],
        },
    )
    .await?;
    let conflict = upload_state(
        &mut requester,
        upload::Command::Commit {
            operation: begun.operation,
        },
    )
    .await?;
    require(
        conflict.phase == upload::Phase::Conflict
            && std::fs::read(directory.join("Owned bytes.bin"))
                .map_err(|error| error.to_string())?
                == preserved,
        "new-file conflict replaced existing bytes",
    )?;
    sdk(requester
        .request(
            upload::Command::Forget { receipt: conflict },
            Duration::from_secs(120),
        )
        .await)?;
    let pending = upload_state(
        &mut requester,
        upload::Command::Begin {
            intent: upload::Intent {
                parent: ROOT_HANDLE.into(),
                name: "Must not publish.bin".into(),
                size: 1,
                sha256: hex::encode(Sha256::digest([9])),
            },
        },
    )
    .await?;
    upload_state(
        &mut requester,
        upload::Command::Chunk {
            operation: pending.operation,
            offset: 0,
            bytes: vec![9],
        },
    )
    .await?;
    let target = FolderPolicyTarget {
        provider_instance: service.persistent_forward_instance.clone(),
        export_id: context.export_id.clone(),
        export_revision: context.revision,
    };
    let empty = sdk(host
        .preview_folder_policy(FolderPolicyPreviewRequest {
            target,
            policy: FolderPolicy {
                version: 1,
                ceiling: FolderRights::default(),
                grants: vec![],
            },
        })
        .await)?;
    let mut listing_requester = upload_open(pair, visitor, &context, true)
        .await?
        .ok_or("original listing requester")?;
    {
        // The real List has read the directory and reserved its response. A
        // policy withdrawal must still prevent live contents from committing.
        let hook = Arc::new(CommitHook {
            reached: Notify::new(),
            release: Notify::new(),
        });
        *service
            .folder_reads
            .before_commit
            .lock()
            .map_err(|_| "upload listing hook")? = Some(hook.clone());
        let listing = listing_requester.request(
            upload::Command::List {
                parent: ROOT_HANDLE.into(),
                cursor: None,
            },
            Duration::from_secs(120),
        );
        tokio::pin!(listing);
        tokio::select! {
            _=&mut listing=>return Err("upload listing bypassed reserved barrier".into()),
            _=hook.reached.notified()=>{},
        }
        let withdrawn = host.update_folder_policy(empty.update).await;
        hook.release.notify_one();
        sdk(withdrawn)?;
        require(
            listing.await.is_err(),
            "revoked live upload directory contents reached peer",
        )?;
    }
    let denied = sdk(requester
        .request(
            upload::Command::Commit {
                operation: pending.operation,
            },
            Duration::from_secs(120),
        )
        .await)?;
    let withdrawn_upload = export
        .new_file_upload_audience()
        .await?
        .ok_or("original armed upload observation missing")?;
    require(
        withdrawn_upload
            .accounts
            .iter()
            .all(|row| !row.can_add_new_files),
        "withdrawal left stale effective additions in the host projection",
    )?;
    require(
        matches!(denied.reply, upload::Reply::Failed { .. })
            && !directory.join("Must not publish.bin").exists(),
        "revoked write published a destination",
    )?;
    let recovered = upload_state(
        &mut requester,
        upload::Command::Get {
            operation: pending.operation,
        },
    )
    .await?;
    require(
        recovered.phase == upload::Phase::Receiving,
        "revoke erased original receiving receipt",
    )?;
    let closure = export.stop_and_join().await;
    require(
        closure.is_closed(),
        "Stop did not join actual upload IO and output owners",
    )?;
    require(
        export.new_file_upload_audience().await?.is_none(),
        "Stop retained live additions eligibility",
    )?;
    let cleanup = export.stop_handle().upload_cleanup()?;
    require(
        cleanup.storage_entered
            && !cleanup.staging_retired
            && cleanup.recovery_locator.is_some()
            && !cleanup.receipts.is_empty(),
        "joined upload receipts lost original staging debt",
    )?;
    let local = export.upload_results()?;
    let cancelled = local
        .iter()
        .find(|row| row.receipt.operation == pending.operation)
        .ok_or("stopped original upload receipt missing")?
        .clone();
    require(
        cancelled.receipt.phase == upload::Phase::Cancelled
            && !directory.join("Must not publish.bin").exists(),
        "Stop misreported original receiving cancellation",
    )?;
    require(
        export.review_again(directory.to_path_buf()).await.is_err(),
        "unacknowledged upload was silently evicted on reuse",
    )?;
    export.acknowledge_upload(cancelled.clone()).await?;
    export.acknowledge_upload(cancelled).await?;
    let cleanup = export.stop_handle().upload_cleanup()?;
    require(
        cleanup.storage_entered
            && cleanup.staging_retired
            && cleanup.recovery_locator.is_none()
            && cleanup.receipts.is_empty(),
        "acknowledgement did not observe actual original staging retirement",
    )?;
    let mut next = export.review_again(directory.to_path_buf()).await?;
    let denied = next.ready().await?;
    require(
        denied
            .audience
            .policy
            .as_ref()
            .is_some_and(|state| state.audience.iter().all(|row| !row.effective.read)),
        "upload Stop/review silently revived withdrawn policy",
    )?;
    // Restore the exact original read-only predecessor through fresh approval,
    // so the following existing real restart still tests saved Read persistence.
    next.preview_policy(FolderPolicy {
        version: 1,
        ceiling: FolderRights {
            read: true,
            write: false,
        },
        grants: vec![FolderGrant {
            principal: FolderPrincipal::Account {
                account: remote.into(),
            },
            rights: FolderRights {
                read: true,
                write: false,
            },
        }],
    })
    .await?;
    *export = next.start().await?;
    require(
        export.stop_and_join().await.is_closed(),
        "acknowledged stopped upload prevented ordinary readonly reapproval",
    )?;
    sdk(host
        .set_group_role(group, remote, GroupRole::Spectator)
        .await)?;
    Ok(())
}
