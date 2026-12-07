//! Owned registry/Review regressions and one ignored real-loopback delivery test.
//! No user profiles, physical devices, external peers, or fake ACK.
#![cfg(all(target_os = "linux", feature = "desktop"))]
use super::*;
use centeral_sdk::live_folder::{PROTOCOL, ROOT_HANDLE};
use centeral_sdk::protocol::{AppRegistration, ResourceRegistration};

const APP: &str = "owned.folder.stop-debt";
const OFFLINE_DEVICE: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const KEY: [u8; 32] = [0x5a; 32];

fn check(value: bool, message: &str) -> Result<(), String> {
    if value { Ok(()) } else { Err(message.into()) }
}

async fn fixture(
    root: &Path,
    offline: bool,
) -> Result<(CenteralService, ResourceRecord, PathBuf), String> {
    let service = CenteralService::open_with_state_key(root.join("provider"), Some(KEY))?;
    check(
        service.network.is_none(),
        "owned offline fixture unexpectedly owns transport",
    )?;
    check(
        !matches!(
            service
                .handle(
                    APP,
                    Request::RegisterApp(AppRegistration {
                        display_name: "Owned stop debt".into(),
                        protocols: vec![PROTOCOL.into()],
                    })
                )
                .await,
            Response::Error { .. }
        ),
        "fixture registration failed",
    )?;
    let Response::Resource(resource) = service
        .handle(
            APP,
            Request::RegisterResource(ResourceRegistration {
                id: "folder".into(),
                display_name: "Owned folder".into(),
                kind: ResourceKind::KeyValue,
                metadata: BTreeMap::new(),
            }),
        )
        .await
    else {
        return Err("fixture resource registration failed".into());
    };
    if offline {
        // Persist a synthetic enrolled device, then use the real strict send path.
        // Its absence of transport is not an injected successful notification.
        let mut state = service.state.lock().await;
        check(
            state.current_device_id != OFFLINE_DEVICE,
            "fixture peer equals this device",
        )?;
        state.devices.push(DeviceRecord {
            id: OFFLINE_DEVICE.into(),
            name: "Owned offline peer".into(),
            platform: "linux".into(),
            added_at: 1,
            last_seen_at: 1,
            current: false,
            revoked: false,
        });
        service.persist(&state)?;
    }
    let folder = root.join("selected-folder");
    std::fs::create_dir(&folder).map_err(|error| error.to_string())?;
    std::fs::write(folder.join("sentinel.txt"), b"keep original bytes")
        .map_err(|error| error.to_string())?;
    Ok((service, resource, folder))
}

async fn descriptor_for(
    service: &CenteralService,
    resource: &ResourceRecord,
) -> Result<ExportDescriptor, String> {
    let state = service.state.lock().await;
    super::super::folder_read_advertisement::folder_export_descriptor(
        &state,
        &resource.key,
        &resource.public_key,
        &state.current_device_id,
    )?
    .ok_or_else(|| "actual folder publication absent".into())
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
#[tokio::test]
async fn late_start_offline_peer_retires_only_local_owners_and_keeps_durable_stop_debt() {
    let temporary = tempfile::tempdir().unwrap();
    let (service, resource, folder) = fixture(temporary.path(), true).await.unwrap();
    let original_state = Arc::downgrade(&service.state);
    let result: Result<PendingWithdrawal, String> = async {
        let mut review = service
            .review_linux_folder(
                APP.into(),
                resource.key.clone(),
                resource.public_key.clone(),
                folder.clone(),
            )
            .await?;
        let ready = review.ready().await?;
        check(
            ready.phase == super::super::folder_read_linux::Phase::Ready,
            "original filesystem opening did not finish",
        )?;
        let stop = review.stop_handle();
        let export = review.start_retained().await?;
        let sharing = export.projection().await?;
        check(
            sharing.phase == super::super::folder_read_linux::Phase::Sharing
                && sharing.context == ready.context
                && sharing.announcement_incomplete,
            "offline announcement failure did not preserve the exact locally sharing owner",
        )?;
        check(
            sharing.error.is_none()
                && sharing.deferred_notification.is_none()
                && service.pending_folder_withdrawals(APP).await?.is_empty(),
            "local sharing fabricated a Start failure or a stopped-notification obligation",
        )?;
        let active = descriptor_for(&service, &resource).await?;
        check(
            active.state == ExportState::Active
                && active.export_id == ready.context.export_id
                && active.export_revision == ready.context.revision
                && active.root == ROOT_HANDLE,
            "locally successful Start did not persist its exact Active publication",
        )?;
        let closed = stop.stop_and_join().await;
        check(
            closed.io_joined
                && !closed.provider_outputs_settled
                && !closed.is_closed()
                && closed.can_release_current_owner(),
            "pending notification was confused with an unjoined local owner or full settlement",
        )?;
        let pending = closed
            .deferred_notification
            .clone()
            .ok_or("no durable exact withdrawal proof")?;
        let mut unjoined = closed.clone();
        unjoined.io_joined = false;
        check(
            !unjoined.can_release_current_owner(),
            "durable notification proof replaced an actual local IO join",
        )?;
        let mut staging_pending = closed.clone();
        staging_pending.local_upload_cleanup_complete = false;
        check(
            staging_pending.can_finish_local_cleanup()
                && !staging_pending.can_release_current_owner(),
            "notification recovery cannot replace actual attachment or staging retirement",
        )?;
        check(
            pending.descriptor.state == ExportState::Stopped
                && pending.descriptor.export_id == active.export_id
                && pending.descriptor.export_revision == active.export_revision
                && pending.resource == resource.key,
            "Stop proof changed original identity or epoch",
        )?;
        check(
            descriptor_for(&service, &resource).await? == pending.descriptor,
            "local descriptor is not the exact Stopped proof",
        )?;
        check(
            service.pending_folder_withdrawals(APP).await? == vec![pending.clone()],
            "pending notification is not retained in the current registry",
        )?;
        let projection = stop.projection()?;
        check(
            projection.io_joined
                && !projection.provider_outputs_settled
                && projection.deferred_notification == Some(pending.clone()),
            "projection hid notification debt or invented settlement",
        )?;
        check(
            std::fs::read(folder.join("sentinel.txt")).map_err(|error| error.to_string())?
                == b"keep original bytes",
            "late Start/Stop modified the selected folder",
        )?;
        drop(stop);
        drop(review);
        drop(export);
        Ok(pending)
    }
    .await;
    // Always attempt actual original joins before reporting an assertion failure.
    let registry_join = service.folder_linux.join().await;
    let storage_join = service.backends.shutdown().await;
    drop(service);
    let pending = result.unwrap();
    registry_join.unwrap();
    storage_join.unwrap();
    assert!(
        original_state.upgrade().is_none(),
        "durable notification debt must not retain a joined Provider through its old cleanup plan"
    );
    let reopened =
        CenteralService::open_with_state_key(temporary.path().join("provider"), Some(KEY)).unwrap();
    let observed = reopened.pending_folder_withdrawals(APP).await;
    let exports = reopened.handle(APP, Request::ListFolderExports).await;
    let joined = reopened.backends.shutdown().await;
    assert_eq!(observed.unwrap(), vec![pending]);
    assert!(
        matches!(exports, Response::FolderExports(rows) if rows.is_empty()),
        "durable notification debt must not reopen an export"
    );
    joined.unwrap();
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
#[tokio::test]
async fn failed_stop_persistence_keeps_original_owner_until_real_retry() {
    let temporary = tempfile::tempdir().unwrap();
    let (service, resource, folder) = fixture(temporary.path(), false).await.unwrap();
    let result: Result<(), String> = async {
        // A real policy commit must fail before local Start success when the
        // original registry cannot be written. Notification status cannot hide it.
        let mut rejected = service
            .review_linux_folder(
                APP.into(),
                resource.key.clone(),
                resource.public_key.clone(),
                folder.clone(),
            )
            .await?;
        let ready = rejected.ready().await?;
        use centeral_sdk::live_folder_policy::{
            FolderGrant, FolderPolicy, FolderPrincipal, FolderRights,
        };
        rejected
            .preview_policy(FolderPolicy {
                version: 1,
                ceiling: FolderRights {
                    read: true,
                    write: false,
                },
                grants: vec![FolderGrant {
                    principal: FolderPrincipal::Account {
                        account: ready.context.account.clone(),
                    },
                    rights: FolderRights {
                        read: true,
                        write: false,
                    },
                }],
            })
            .await?;
        let base = temporary.path().join("provider");
        let parked = temporary.path().join("provider-retained");
        std::fs::rename(&base, &parked).map_err(|error| error.to_string())?;
        if let Err(error) = std::fs::write(&base, b"owned prepublication persistence blocker") {
            let remove = if base.exists() {
                std::fs::remove_file(&base)
            } else {
                Ok(())
            };
            let restore = std::fs::rename(&parked, &base);
            return Err(format!(
                "owned Start blocker failed: {error}; remove {remove:?}; restore {restore:?}"
            ));
        }
        let start_failed = rejected.start_retained().await.is_err();
        std::fs::remove_file(&base).map_err(|error| error.to_string())?;
        std::fs::rename(&parked, &base).map_err(|error| error.to_string())?;
        let rejected_view = rejected.projection()?;
        let rejected_close = rejected.close().await;
        check(
            start_failed
                && rejected_view.phase != super::super::folder_read_linux::Phase::Sharing
                && !rejected_view.announcement_incomplete,
            "policy persistence failure was reclassified as locally successful sharing",
        )?;
        check(
            rejected_close.is_closed()
                && rejected_close.can_release_current_owner()
                && !rejected_close.errors.is_empty()
                && rejected.recover_stopped_export()?.is_none(),
            "failed original policy commit lost its cleanup diagnostic or retained an export",
        )?;
        check(
            service.state.lock().await.folder_advertisements.is_empty(),
            "rejected policy persistence published an Active advertisement",
        )?;
        drop(rejected);
        let review = service
            .review_linux_folder(
                APP.into(),
                resource.key.clone(),
                resource.public_key.clone(),
                folder.clone(),
            )
            .await?;
        review.ready().await?;
        let mut export = review.start().await?;
        let first_epoch = export.projection().await?.context;
        std::fs::rename(&base, &parked).map_err(|error| error.to_string())?;
        if let Err(error) = std::fs::write(&base, b"owned temporary persistence blocker") {
            let remove = if base.exists() {
                std::fs::remove_file(&base)
            } else {
                Ok(())
            };
            let restore = std::fs::rename(&parked, &base);
            return Err(format!(
                "owned fixture blocker failed: {error}; remove {remove:?}; restore {restore:?}"
            ));
        }
        let failed = export.stop_and_join().await;
        // Restore only the owned fixture before assertions or the original retry.
        std::fs::remove_file(&base).map_err(|error| error.to_string())?;
        std::fs::rename(&parked, &base).map_err(|error| error.to_string())?;
        check(
            !failed.provider_outputs_settled
                && !failed.can_release_current_owner()
                && failed.deferred_notification.is_none()
                && !failed.errors.is_empty(),
            "generic persistence failure became durable notification proof",
        )?;
        let retried = export.stop_and_join().await;
        check(
            retried.io_joined
                && retried.provider_outputs_settled
                && retried.is_closed()
                && retried.can_release_current_owner()
                && retried.deferred_notification.is_none(),
            "restored persistence did not settle the original no-recipient local owner",
        )?;
        check(
            service.pending_folder_withdrawals(APP).await?.is_empty(),
            "first withdrawal with no recipients fabricated a notification obligation",
        )?;

        // A second ordinary review keeps the same owned folder/resource but
        // exercises a real Stopped state/marker commit before the proof barrier.
        {
            let mut state = service.state.lock().await;
            state.devices.push(DeviceRecord {
                id: OFFLINE_DEVICE.into(),
                name: "Owned barrier peer".into(),
                platform: "linux".into(),
                added_at: 1,
                last_seen_at: 1,
                current: false,
                revoked: false,
            });
            service.persist(&state)?;
        }
        let mut next = export.review_again(folder).await?;
        let ready = next.ready().await?;
        check(
            ready.context.export_id == first_epoch.export_id
                && ready.context.revision == first_epoch.revision + 1,
            "reapproval did not retain the original resource epoch chain",
        )?;
        let next_export = next.start_retained().await?;
        let sharing = next_export.projection().await?;
        check(
            sharing.phase == super::super::folder_read_linux::Phase::Sharing
                && sharing.context == ready.context
                && sharing.announcement_incomplete,
            "second local Start did not retain its exact incomplete announcement status",
        )?;
        let active = descriptor_for(&service, &resource).await?;
        check(
            active.state == ExportState::Active
                && active.export_id == ready.context.export_id
                && active.export_revision == ready.context.revision,
            "second local Start did not retain its actual publication",
        )?;
        service
            .folder_withdrawal_barrier_failure
            .store(true, std::sync::atomic::Ordering::Release);
        let unconfirmed = next.close().await;
        // This scoped injection rejects the production postcommit proof barrier;
        // it does not claim that an OS fsync syscall actually failed.
        service
            .folder_withdrawal_barrier_failure
            .store(false, std::sync::atomic::Ordering::Release);
        check(
            unconfirmed.io_joined
                && !unconfirmed.provider_outputs_settled
                && !unconfirmed.can_release_current_owner()
                && unconfirmed.deferred_notification.is_none()
                && unconfirmed
                    .errors
                    .iter()
                    .any(|error| error == "Folder withdrawal durability barrier failed"),
            "committed Stop bypassed its failed directory-durability proof barrier",
        )?;
        let pending = service.pending_folder_withdrawals(APP).await?;
        check(
            pending.len() == 1
                && pending[0].descriptor.state == ExportState::Stopped
                && pending[0].descriptor.export_id == active.export_id
                && pending[0].descriptor.export_revision == active.export_revision,
            "postcommit barrier failure rolled back or replaced the actual Stopped marker",
        )?;
        let saved = load_state(&temporary.path().join("provider"), Some(&KEY))?;
        check(
            saved
                .folder_stop_notifications
                .values()
                .flat_map(BTreeMap::values)
                .cloned()
                .collect::<Vec<_>>()
                == pending,
            "committed encrypted registry did not retain the exact withdrawal marker",
        )?;
        check(
            super::super::folder_read_advertisement::folder_export_descriptor(
                &saved,
                &resource.key,
                &resource.public_key,
                &saved.current_device_id,
            )? == Some(pending[0].descriptor.clone()),
            "saved descriptor does not prove the state replacement preceded barrier failure",
        )?;
        let settled_local = next.close().await;
        check(
            settled_local.io_joined
                && !settled_local.provider_outputs_settled
                && !settled_local.is_closed()
                && settled_local.can_release_current_owner()
                && settled_local.deferred_notification.as_ref() == pending.first(),
            "same original cleanup did not gain only local release after the real barrier retry",
        )?;
        check(
            service.pending_folder_withdrawals(APP).await? == pending,
            "retry invented an offline notification or consumed its durable marker",
        )?;
        drop(next_export);
        Ok(())
    }
    .await;
    let registry_join = service.folder_linux.join().await;
    let storage_join = service.backends.shutdown().await;
    result.unwrap();
    registry_join.unwrap();
    storage_join.unwrap();
}

/// Local sharing with an offline enrolled device, actual authorized reads, and
/// Stop notification convergence. No replay owner is stopped here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "owned encrypted-loopback withdrawal delivery; coordinator dispatch only"]
async fn stopped_descriptor_reaches_real_peer_and_retires_durable_notification() {
    use super::super::loopback_goodput::OwnedGoodputPair;
    use centeral_sdk::live_folder::{FolderReadOperation, FolderReadResult};
    use centeral_sdk::live_folder_request::{FolderRequester, RequestContext, RequestOperation};
    use centeral_sdk::protocol::SessionOperationId;
    use std::future::Future;
    use std::time::Duration;

    // Keep authorization/content identity stable across an ordinary retry. Its
    // own new notification token/group ordering revision is not a new export.
    fn identity(
        state: &ServiceState,
        resource: &ResourceRecord,
        group_id: &str,
    ) -> Result<Vec<u8>, String> {
        let mut resources = state.resources.iter().filter(|row| row.key == resource.key);
        let current = resources.next().ok_or("original resource disappeared")?;
        check(
            resources.next().is_none()
                && current.public_key == resource.public_key
                && !state.pending_resource_deletions.contains(&resource.key),
            "resource identity/deletion changed",
        )?;
        let owner = state
            .resource_owners
            .get(&resource_entity_id(&resource.key))
            .ok_or("original resource owner disappeared")?;
        check(
            owner == &state.local_public_key,
            "original resource ownership changed",
        )?;
        let mut groups = state.groups.iter().filter(|row| row.id == group_id);
        let group = groups
            .next()
            .ok_or("authorized recipient group disappeared")?;
        check(
            groups.next().is_none() && group.resources.contains(&resource.key),
            "recipient group/resource authorization changed",
        )?;
        serde_json::to_vec(&(
            &state.local_public_key,
            &state.current_device_id,
            current,
            owner,
            group,
        ))
        .map_err(|error| error.to_string())
    }

    let mut pair = OwnedGoodputPair::new().expect("retained owned notification fixture");
    let root = pair.root().to_path_buf();
    let mut observations = serde_json::Map::new();
    let exercise = {
        let future = async {
            pair.setup().await?;
            // These ordinary handles share the actual fixture owners. No copied
            // ServiceState, alternate base path, backend, or transport is used.
            let service = pair.service(0)?;
            let peer = pair.service(1)?;
            let host = pair.client(0, APP).await?;
            let visitor = pair.client(1, APP).await?;
            let recipient = pair.side(1)?.account_id.clone();
            host.register_app("Owned withdrawal sender", vec![PROTOCOL.into()])
                .await
                .map_err(|error| error.to_string())?;
            visitor
                .register_app("Owned withdrawal recipient", vec![PROTOCOL.into()])
                .await
                .map_err(|error| error.to_string())?;
            let resource = host
                .register_resource(
                    "folder",
                    "Owned withdrawal folder",
                    ResourceKind::KeyValue,
                    BTreeMap::new(),
                )
                .await
                .map_err(|error| error.to_string())?;
            let group = host
                .create_group("Owned withdrawal recipients")
                .await
                .map_err(|error| error.to_string())?;
            host.add_group_member(&group.id, &recipient, GroupRole::Spectator)
                .await
                .map_err(|error| error.to_string())?;
            host.share_resource(&group.id, &resource.key.resource_id)
                .await
                .map_err(|error| error.to_string())?;
            {
                let mut state = service.state.lock().await;
                check(
                    state.current_device_id != OFFLINE_DEVICE
                        && !state
                            .devices
                            .iter()
                            .any(|device| device.id == OFFLINE_DEVICE),
                    "synthetic offline identity is not distinct",
                )?;
                state.devices.push(DeviceRecord {
                    id: OFFLINE_DEVICE.into(),
                    name: "Owned offline target".into(),
                    platform: "linux".into(),
                    added_at: 1,
                    last_seen_at: 1,
                    current: false,
                    revoked: false,
                });
                service.persist(&state)?;
            }
            let folder = root.join("selected-withdrawal-folder");
            std::fs::create_dir(&folder).map_err(|error| error.to_string())?;
            std::fs::write(folder.join("sentinel.txt"), b"preserve owned folder bytes")
                .map_err(|error| error.to_string())?;
            let mut review = service
                .review_linux_folder(
                    APP.into(),
                    resource.key.clone(),
                    resource.public_key.clone(),
                    folder.clone(),
                )
                .await?;
            let ready = review.ready().await?;
            let stop = review.stop_handle();
            let export = review.start_retained().await?;
            let sharing = export.projection().await?;
            check(
                sharing.phase == super::super::folder_read_linux::Phase::Sharing
                    && sharing.context == ready.context
                    && sharing.announcement_incomplete,
                "offline target prevented exact local sharing or its failed announcement was hidden",
            )?;
            check(
                sharing.error.is_none() && sharing.deferred_notification.is_none(),
                "incomplete Active announcement became a Start error or Stopped debt",
            )?;
            observations.insert("local_start".into(), serde_json::json!({
                "export_id":sharing.context.export_id,"export_revision":sharing.context.revision,
                "sharing":true,"announcement_incomplete":sharing.announcement_incomplete,
            }));
            let active = descriptor_for(&service, &resource).await?;
            check(
                active.state == ExportState::Active
                    && active.export_id == ready.context.export_id
                    && active.export_revision == ready.context.revision,
                "local Start did not preserve its exact Active publication",
            )?;
            loop {
                let state = peer.state.lock().await;
                let observed = if state.resources.iter().any(|row| row.key == resource.key) {
                    super::super::folder_read_advertisement::folder_export_descriptor(
                        &state,
                        &resource.key,
                        &resource.public_key,
                        &active.host_device,
                    )?
                } else {
                    None
                };
                if observed.as_ref() == Some(&active) {
                    break;
                }
                drop(state);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // The real authorized peer must use the same live host. A visible
            // Active hint or successful local Start alone cannot prove reading.
            let mut cursor = visitor
                .poll_events(0, 512)
                .await
                .map_err(|error| error.to_string())?
                .last()
                .map_or(0, |event| event.sequence);
            let operation = SessionOperationId {
                namespace: hex::encode(rand::random::<[u8; 16]>()),
                sequence: 1,
            };
            std::fs::write(
                root.join("folder-read-before-stop-intent.json"),
                serde_json::to_vec(&operation).map_err(|error| error.to_string())?,
            )
            .map_err(|error| error.to_string())?;
            let opened = visitor
                .open_session_idempotent(
                    operation,
                    Target::AccountDevice {
                        public_key: active.host_account.clone(),
                        device_id: active.host_device.clone(),
                    },
                    PROTOCOL,
                    SessionTransport::ReliableStream,
                    BTreeMap::from([
                        (
                            "centeral.live_folder.export_id".into(),
                            active.export_id.clone(),
                        ),
                        (
                            "centeral.live_folder.export_revision".into(),
                            active.export_revision.to_string(),
                        ),
                    ]),
                )
                .await
                .map_err(|error| error.to_string())?;
            let session = opened.id;
            observations.insert("read_session".into(), serde_json::json!(session));
            let observed = 'opened: loop {
                for event in visitor
                    .wait_events(cursor, 128, Duration::from_millis(250))
                    .await
                    .map_err(|error| error.to_string())?
                {
                    cursor = cursor.max(event.sequence);
                    if let Event::SessionChanged(row) = &event.event
                        && row.id == session
                    {
                        if row.status == SessionStatus::Open {
                            break 'opened event;
                        }
                        check(
                            !matches!(row.status, SessionStatus::Closed | SessionStatus::Rejected),
                            "locally sharing host rejected its authorized connected reader",
                        )?;
                    }
                }
            };
            let Event::SessionChanged(opened) = &observed.event else {
                return Err("exact Open event unavailable".into());
            };
            let authenticated_peer = visitor
                .session_peer(&session)
                .await
                .map_err(|error| error.to_string())?;
            check(
                authenticated_peer.account_public_key == active.host_account
                    && authenticated_peer.device_id == active.host_device
                    && authenticated_peer.initiated_by_local,
                "reader's actual authenticated peer changed",
            )?;
            let context = RequestContext {
                registration: visitor
                    .app_registration_binding()
                    .await
                    .map_err(|error| error.to_string())?
                    .ok_or("original reader registration unavailable")?,
                session: opened.clone(),
                peer: authenticated_peer,
                export_id: active.export_id.clone(),
                export_revision: active.export_revision,
            };
            let mut requester = FolderRequester::adopt(pair.side(1)?.endpoint, context, observed)
                .await
                .map_err(|error| error.to_string())?;
            let (listed_id, listed) = requester
                .request(
                    RequestOperation::Browse {
                        operation: FolderReadOperation::List {
                            directory: ROOT_HANDLE.into(),
                            cursor: None,
                        },
                    },
                    Duration::from_secs(120),
                )
                .await
                .map_err(|error| error.to_string())?;
            let [
                FolderReadResult::Entries {
                    entries,
                    next_cursor: None,
                },
            ] = listed.as_slice()
            else {
                return Err("exact root listing unavailable".into());
            };
            check(
                listed_id == 1
                    && entries.len() == 1
                    && entries[0].name == "sentinel.txt"
                    && entries[0].size == Some(b"preserve owned folder bytes".len() as u64),
                "authorized reader observed different owned contents",
            )?;
            let item = entries[0].handle.clone();
            requester
                .acknowledge(listed_id)
                .map_err(|error| error.to_string())?;
            let (read_id, read) = requester
                .request(
                    RequestOperation::Browse {
                        operation: FolderReadOperation::ReadRange {
                            item,
                            offset: 0,
                            length: b"preserve owned folder bytes".len() as u32,
                        },
                    },
                    Duration::from_secs(120),
                )
                .await
                .map_err(|error| error.to_string())?;
            let received = read
                .iter()
                .filter_map(|row| match row {
                    FolderReadResult::Chunk { bytes, .. } => Some(bytes.as_slice()),
                    _ => None,
                })
                .flatten()
                .copied()
                .collect::<Vec<_>>();
            check(
                read_id == 2 && received == b"preserve owned folder bytes",
                "authorized connected peer could not read exact bytes while another enrolled device was offline",
            )?;
            let original_host_session = {
                let state = service.state.lock().await;
                let current = state
                    .sessions
                    .iter()
                    .find(|row| row.id == session && row.owner_app == APP)
                    .ok_or("original host session unavailable before Close")?;
                check(
                    current.status == SessionStatus::Open,
                    "original host session closed before the reader's Close",
                )?;
                current.clone()
            };
            requester
                .acknowledge(read_id)
                .map_err(|error| error.to_string())?;
            requester
                .acknowledge_and_close()
                .await
                .map_err(|error| error.to_string())?;
            loop {
                let closed = {
                    let state = service.state.lock().await;
                    let current = state
                        .sessions
                        .iter()
                        .find(|row| row.id == session && row.owner_app == APP)
                        .ok_or("original host session disappeared during Close")?;
                    check(
                        CenteralService::same_session_identity(current, &original_host_session),
                        "original host session identity changed during Close",
                    )?;
                    current.status == SessionStatus::Closed
                };
                if closed {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            observations.insert(
                "authorized_read".into(),
                serde_json::json!({
                    "bytes":received.len(),"exact_bytes":true,"host_observed_session_closed":true,
                }),
            );
            drop(requester);
            let first = stop.stop_and_join().await;
            observations.insert(
                "first_original_closure".into(),
                serde_json::json!(format!("{first:?}")),
            );
            check(
                first.can_release_current_owner()
                    && !first.provider_outputs_settled
                    && !first.is_closed(),
                "first Stop did not join local owners with honest offline notification debt",
            )?;
            let pending = first
                .deferred_notification
                .clone()
                .ok_or("exact initial withdrawal marker absent")?;
            let mut expected = active;
            expected.state = ExportState::Stopped;
            check(
                pending.resource == resource.key && pending.descriptor == expected,
                "withdrawal changed the original export epoch or resource",
            )?;
            let expected_identity = {
                let state = service.state.lock().await;
                let group_now = state
                    .groups
                    .iter()
                    .find(|row| row.id == group.id)
                    .ok_or("owned group unavailable")?;
                check(
                    group_now.members.iter().any(|member| {
                        member.public_key == recipient && member.role == GroupRole::Spectator
                    }) && group_now.members.iter().any(|member| {
                        member.public_key == state.local_public_key
                            && member.role == GroupRole::Admin
                    }),
                    "actual remote recipient or original administrator missing",
                )?;
                check(
                    state
                        .folder_stop_notifications
                        .values()
                        .flat_map(BTreeMap::values)
                        .cloned()
                        .collect::<Vec<_>>()
                        == vec![pending.clone()],
                    "offline target did not retain the exact initial marker",
                )?;
                let saved = load_state(&service.base_path, service.state_key.as_ref())?;
                check(
                    saved
                        .folder_stop_notifications
                        .values()
                        .flat_map(BTreeMap::values)
                        .cloned()
                        .collect::<Vec<_>>()
                        == vec![pending.clone()],
                    "initial marker was not saved in the owned registry",
                )?;
                identity(&state, &resource, &group.id)?
            };
            observations.insert("initial_pending".into(), serde_json::json!(pending));
            // The real group target stays authorized. Only the synthetic offline
            // enrolled device is revoked through the normal supported API.
            check(
                matches!(
                    service
                        .handle(
                            APP,
                            Request::RevokeDevice {
                                device_id: OFFLINE_DEVICE.into()
                            }
                        )
                        .await,
                    Response::Applied
                ),
                "ordinary offline-device revocation failed",
            )?;
            let retried = stop.stop_and_join().await;
            observations.insert(
                "retried_original_closure".into(),
                serde_json::json!(format!("{retried:?}")),
            );
            check(
                retried.can_release_current_owner(),
                "original retry failed actual local cleanup",
            )?;
            // Its historical closure may name pending debt which a concurrent
            // normal replay already retired. Do not require that token to stay
            // present, assign success to one sender, or clear old failure text.
            loop {
                let host_settled = {
                    let state = service.state.lock().await;
                    check(
                        identity(&state, &resource, &group.id)? == expected_identity,
                        "delivery changed the host/account/resource or recipient authorization",
                    )?;
                    check(
                        super::super::folder_read_advertisement::folder_export_descriptor(
                            &state,
                            &resource.key,
                            &resource.public_key,
                            &expected.host_device,
                        )? == Some(expected.clone()),
                        "delivery replaced the exact local Stopped descriptor",
                    )?;
                    check(
                        state
                            .devices
                            .iter()
                            .any(|device| device.id == OFFLINE_DEVICE && device.revoked),
                        "offline fixture device was not revoked",
                    )?;
                    check(
                        state
                            .folder_stop_notifications
                            .values()
                            .flat_map(BTreeMap::values)
                            .all(|row| row.resource == resource.key && row.descriptor == expected),
                        "notification recovery changed export identity or created unrelated debt",
                    )?;
                    if state.folder_stop_notifications.is_empty() {
                        // Hold the original state lock while loading its saved
                        // registry, so this is a coherent memory/disk observation.
                        let saved = load_state(&service.base_path, service.state_key.as_ref())?;
                        check(
                            saved.folder_stop_notifications.is_empty(),
                            "retired marker remains in the saved registry",
                        )?;
                        check(
                            identity(&saved, &resource, &group.id)? == expected_identity,
                            "saved delivery state changed original authorization",
                        )?;
                        check(
                            super::super::folder_read_advertisement::folder_export_descriptor(
                                &saved,
                                &resource.key,
                                &resource.public_key,
                                &expected.host_device,
                            )? == Some(expected.clone()),
                            "saved delivery state replaced the exact Stopped descriptor",
                        )?;
                        true
                    } else {
                        false
                    }
                };
                let remote = {
                    let state = peer.state.lock().await;
                    check(
                        state.local_public_key == recipient,
                        "actual peer account changed",
                    )?;
                    if state.resources.iter().any(|row| row.key == resource.key) {
                        super::super::folder_read_advertisement::folder_export_descriptor(
                            &state,
                            &resource.key,
                            &resource.public_key,
                            &expected.host_device,
                        )?
                    } else {
                        None
                    }
                };
                if let Some(remote) = &remote {
                    let mut same_active = expected.clone();
                    same_active.state = ExportState::Active;
                    check(
                        remote == &expected || remote == &same_active,
                        "peer observed a different export identity/epoch",
                    )?;
                }
                if host_settled && remote.as_ref() == Some(&expected) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            observations.insert("exact_peer_stopped".into(), serde_json::json!(expected));
            observations.insert(
                "live_and_saved_markers_empty".into(),
                serde_json::json!(true),
            );
            check(
                std::fs::read(folder.join("sentinel.txt")).map_err(|error| error.to_string())?
                    == b"preserve owned folder bytes",
                "notification recovery modified selected folder bytes",
            )?;
            // All exercise-local aliases drop before ordinary pair cleanup. On
            // any earlier error/timeout the fixture retains its original owners.
            drop(stop);
            drop(review);
            drop(export);
            drop(visitor);
            drop(host);
            drop(peer);
            drop(service);
            Ok::<(), String>(())
        };
        tokio::pin!(future);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                future.as_mut().poll(cx)
            })) {
                Ok(value) => value,
                Err(_) => std::task::Poll::Ready(Err(
                    "withdrawal fixture panicked; original owners retained".into(),
                )),
            }
        });
        tokio::time::timeout(Duration::from_secs(120), guarded).await
    };
    let cleanup = tokio::time::timeout(Duration::from_secs(60), pair.cleanup()).await;
    let remaining = pair.owned_remaining();
    let passed =
        matches!(exercise, Ok(Ok(()))) && matches!(cleanup, Ok(Ok(()))) && remaining.is_empty();
    let receipt = serde_json::json!({"passed":passed,"exercise":format!("{exercise:?}"),
        "observations":observations,"cleanup":format!("{cleanup:?}"),"owned_remaining":remaining,
        "remote_ack_claimed":false,"physical_lan":false,"sender_attribution":"normal foreground or background delivery",
        "scope":"Local Sharing with incomplete announcements, actual authorized peer bytes, exact Stopped notification retirement and original owned cleanup"});
    let saved = serde_json::to_vec_pretty(&receipt)
        .map_err(|error| error.to_string())
        .and_then(|bytes| {
            std::fs::write(root.join("folder-withdrawal-positive-result.json"), bytes)
                .map_err(|error| error.to_string())
        });
    if !matches!(cleanup, Ok(Ok(()))) || !remaining.is_empty() {
        std::mem::forget(pair);
    }
    assert!(
        passed && saved.is_ok(),
        "withdrawal fixture {}: {receipt}; receipt write {saved:?}",
        root.display()
    );
}
