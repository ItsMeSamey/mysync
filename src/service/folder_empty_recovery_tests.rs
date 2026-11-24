//! Owned persisted-state simulation, not a killed-process/crash-cut test.
//! Uses the existing in-process service and real Store/ledger/Review APIs.
use super::*;
use crate::service::folder_upload_linux_io::{
    Store,
    recovery::{LedgerOwner, RetirementPhase},
};
use cap_std::fs::Dir;
use centeral_sdk::live_folder_policy::{FolderGrant, FolderPolicy, FolderPrincipal, FolderRights};
use centeral_sdk::live_folder_upload as upload_wire;
use centeral_sdk::protocol::{AppRegistration, ResourceRegistration};
use sha2::{Digest, Sha256};
use std::{io::Write, path::Path};

const APP: &str = "owned.empty-recovery";
const KEY: [u8; 32] = [0x6b; 32];
fn check(value: bool, message: &str) -> Result<()> {
    if value { Ok(()) } else { Err(message.into()) }
}
fn save(path: &Path, value: &serde_json::Value) -> Result<String> {
    let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    let temporary = path.join("fixture-operations.tmp");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| error.to_string())?;
    file.write_all(&bytes).map_err(|error| error.to_string())?;
    file.sync_all().map_err(|error| error.to_string())?;
    std::fs::rename(&temporary, path.join("operations.json")).map_err(|error| error.to_string())?;
    std::fs::File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| error.to_string())?;
    Ok(hex::encode(Sha256::digest(bytes)))
}
fn journal(
    scope: &centeral_sdk::live_folder_policy::FolderPolicyScope,
    selected: &Path,
    namespace: &str,
) -> serde_json::Value {
    serde_json::json!({"version":1,"account":scope.account,"namespace":namespace,
        "sequence":0,"pending":false,"destination":null,"host_upload":{
            "profile":upload_wire::UploadProfile::LegacyV1,"scope":scope,"local_path":selected,
            "policy":null,"policy_revision":null,"recovery_locator":null,"consumed":[],"retired":false}})
}
fn prepared(value: &mut serde_json::Value, anchor: &RecoveryAnchor) -> Result<()> {
    value["host_upload"]["profile"] =
        serde_json::to_value(anchor.approval.base()).map_err(|error| error.to_string())?;
    value["host_upload"]["alternate_profile"] =
        serde_json::to_value(anchor.approval.alternate()).map_err(|error| error.to_string())?;
    value["host_upload"]["recovery_anchor"] =
        serde_json::to_value(anchor).map_err(|error| error.to_string())?;
    value["host_upload"]["recovery_locator"] =
        serde_json::Value::String(anchor.staging_name.clone());
    Ok(())
}

#[tokio::test]
async fn exact_stopped_reopen_uses_real_empty_stage_and_keeps_notification_debt() {
    let temporary = tempfile::tempdir().unwrap();
    let base = temporary.path().join("provider");
    let selected = temporary.path().join("selected");
    let warm_ledger = temporary.path().join("warm-ledger");
    let cold_ledger = temporary.path().join("cold-ledger");
    for path in [&selected, &warm_ledger, &cold_ledger] {
        std::fs::create_dir(path).unwrap();
    }
    // Normal owned requester initialization creates this empty file before the
    // concrete owner acquires its lock. Recovery/reopen never recreates it.
    for path in [&warm_ledger, &cold_ledger] {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path.join("owner.lock"))
            .unwrap()
            .sync_all()
            .unwrap();
        std::fs::File::open(path).unwrap().sync_all().unwrap();
    }
    std::fs::write(selected.join("sentinel.txt"), b"preserve this destination").unwrap();
    let service = CenteralService::open_with_state_key(base.clone(), Some(KEY)).unwrap();
    let outcome: Result<(
        ResourceRecord,
        RecoveryAnchor,
        serde_json::Value,
        Vec<super::super::super::folder_stop_notification::PendingWithdrawal>,
    )> = async {
        check(
            service.network.is_none(),
            "owned fixture unexpectedly has a network",
        )?;
        let registered = service
            .handle(
                APP,
                Request::RegisterApp(AppRegistration {
                    display_name: "Owned empty recovery".into(),
                    protocols: vec![
                        wire::PROTOCOL.into(),
                        upload_wire::PROTOCOL.into(),
                        upload_wire::UploadProfile::streaming().protocol().into(),
                    ],
                }),
            )
            .await;
        check(
            !matches!(registered, Response::Error { .. }),
            "fixture app registration failed",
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
        let account = {
            let mut state = service.state.lock().await;
            state.devices.push(DeviceRecord {
                id: "d".repeat(64),
                name: "Owned offline peer".into(),
                platform: "linux".into(),
                added_at: 1,
                last_seen_at: 1,
                current: false,
                revoked: false,
            });
            service.persist(&state)?;
            state.local_public_key.clone()
        };
        let mut review = service
            .review_linux_folder(
                APP.into(),
                resource.key.clone(),
                resource.public_key.clone(),
                selected.clone(),
            )
            .await?;
        let ready = review.ready().await?;
        let scope = ready
            .audience
            .policy
            .as_ref()
            .ok_or("initial policy absent")?
            .scope
            .clone();
        let mut warm = journal(&scope, &selected, &"1".repeat(32));
        save(&warm_ledger, &warm)?;
        let ledger = LedgerOwner::acquire(
            Dir::open_ambient_dir(&warm_ledger, cap_std::ambient_authority())
                .map_err(|error| error.to_string())?,
        )?;
        let normal = review
            .prepare_new_file_uploads_with_recovery(
                FolderPolicy {
                    version: 1,
                    ceiling: FolderRights {
                        read: true,
                        write: true,
                    },
                    grants: vec![FolderGrant {
                        principal: FolderPrincipal::Account { account },
                        rights: FolderRights {
                            read: true,
                            write: true,
                        },
                    }],
                },
                &ledger,
            )
            .await
            .map_err(|error| format!("warm preparation: {error}"))?;
        let normal_anchor = normal
            .recovery_anchor
            .ok_or("owned filesystem lacks required recovery identity")?;
        check(
            normal_anchor.scope == scope,
            "warm preparation rewrote the original authorization scope",
        )?;
        check(
            normal_anchor.scope.root_binding != normal_anchor.root.birth_identity,
            "fixture did not distinguish authorization and physical root bindings",
        )?;
        prepared(&mut warm, &normal_anchor)?;
        save(&warm_ledger, &warm)?;
        let export = review
            .start_retained()
            .await
            .map_err(|error| format!("warm Start: {error}"))?;
        {
            let mut state = service.state.lock().await;
            check(
                validate_context(&service, &state, &review.owner, &normal_anchor).is_err(),
                "Active publication admitted empty cleanup",
            )?;
            // Deliberate in-memory mismatch only, under the lock and restored
            // before leaving it. The real persisted advertisement remains Active.
            // The retired-policy guard can also refuse here; the isolated
            // saved/current descriptor mismatch is checked after ordinary Stop.
            let entity = resource_entity_id(&resource.key);
            let previous = state
                .folder_advertisements
                .get_mut(&entity)
                .and_then(|hosts| hosts.get_mut(&scope.device))
                .ok_or("active descriptor absent")?
                .clone();
            state
                .folder_advertisements
                .get_mut(&entity)
                .unwrap()
                .get_mut(&scope.device)
                .unwrap()
                .state = ExportState::Stopped;
            let rejected = validate_persisted_stop(&service, &state, &normal_anchor).is_err();
            *state
                .folder_advertisements
                .get_mut(&entity)
                .unwrap()
                .get_mut(&scope.device)
                .unwrap() = previous;
            check(
                rejected,
                "in-memory Stopped was mistaken for persisted Stopped",
            )?;
        }
        let stop = export.stop_handle();
        let closed = stop.stop_and_join().await;
        check(
            closed.can_release_current_owner() && closed.deferred_notification.is_some(),
            "warm Stop: ordinary local Stop failed or erased the actual offline notification debt",
        )?;
        check(
            !selected.join(&normal_anchor.staging_name).exists(),
            "normal warm empty Store did not retire",
        )?;
        let pending = service.pending_folder_withdrawals(APP).await?;
        check(
            !pending.is_empty(),
            "fixture did not retain real notification debt",
        )?;
        drop(stop);
        drop(export);
        drop(review);
        drop(ledger);

        // Explicit persisted-state fixture boundary: a new owned stage is seeded
        // by the real low-level Store against the ordinarily persisted Stopped
        // binding, then its descriptors are dropped. This does NOT claim that
        // normal Review.close left its original warm stage behind or killed a process.
        let mut value = journal(&scope, &selected, &"2".repeat(32));
        save(&cold_ledger, &value)?;
        let ledger = LedgerOwner::acquire(
            Dir::open_ambient_dir(&cold_ledger, cap_std::ambient_authority())
                .map_err(|error| error.to_string())?,
        )?;
        let stopped = AtomicBool::new(false);
        let root = io::Root::open(&selected, &stopped)
            .map_err(|error| format!("cold fixture root: {error}"))?;
        let mut store = Store::prepare_recoverable(
            root.upload_root(&stopped)?,
            upload_wire::UploadApproval::with_large_chunks(),
            scope,
            Some(&normal_anchor.root.birth_identity),
            &ledger,
        )
        .map_err(|error| format!("cold fixture preparation: {error}"))?;
        store
            .initialize()
            .map_err(|error| format!("cold fixture initialization: {error}"))?;
        let anchor = store
            .recovery_anchor()
            .ok_or("fixture recovery anchor absent")?;
        prepared(&mut value, &anchor)?;
        save(&cold_ledger, &value)?;
        drop(store);
        drop(root);
        drop(ledger);
        Ok((resource, anchor, value, pending))
    }
    .await;
    let original_join = service.folder_linux.join().await;
    let original_backends = service.backends.shutdown().await;
    drop(service);
    let (resource, anchor, mut value, pending) = outcome.unwrap();
    original_join.unwrap();
    original_backends.unwrap();

    let reopened =
        CenteralService::open_with_state_key(base, Some(KEY)).expect("reopen original Provider");
    let completed: Result<()> = async {
        let ledger = LedgerOwner::acquire(
            Dir::open_ambient_dir(&cold_ledger, cap_std::ambient_authority())
                .map_err(|error| error.to_string())?,
        )?;
        let review = reopened
            .review_linux_folder(
                APP.into(),
                resource.key.clone(),
                resource.public_key,
                selected.clone(),
            )
            .await
            .map_err(|error| format!("reopened Review: {error}"))?;
        check(
            review.provider_instance() != anchor.scope.target.provider_instance,
            "fixture did not cross a real fresh Provider generation",
        )?;
        review
            .ready()
            .await
            .map_err(|error| format!("reopened Review readiness: {error}"))?;
        {
            let mut state = reopened.state.lock().await;
            validate_context(&reopened, &state, &review.owner, &anchor)?;
            validate_persisted_stop(&reopened, &state, &anchor)?;
            let mut wrong_scope = anchor.clone();
            wrong_scope.scope.root_binding.replace_range(
                ..1,
                if anchor.scope.root_binding.starts_with('0') {
                    "1"
                } else {
                    "0"
                },
            );
            check(
                validate_context(&reopened, &state, &review.owner, &wrong_scope).is_err(),
                "eligible stopped context accepted a different original authorization binding",
            )?;
            let mut wrong_root = anchor.clone();
            wrong_root.root.birth_identity.replace_range(
                ..1,
                if anchor.root.birth_identity.starts_with('0') {
                    "1"
                } else {
                    "0"
                },
            );
            check(
                validate_context(&reopened, &state, &review.owner, &wrong_root).is_err(),
                "eligible stopped context accepted a different physical root",
            )?;
            check(
                crate::service::folder_read_policy::validate_retired_recovery_binding(
                    &state,
                    &anchor.scope,
                    &wrong_root.root.birth_identity,
                )
                .is_err(),
                "original retired policy accepted a different physical root",
            )?;
            // Both policies remain genuinely retired, so this rejection isolates
            // current-versus-authenticated-saved advertisement disagreement.
            let entity = resource_entity_id(&anchor.scope.resource);
            let previous = state
                .folder_advertisements
                .get_mut(&entity)
                .and_then(|hosts| hosts.get_mut(&anchor.scope.device))
                .ok_or("stopped descriptor absent")?
                .clone();
            state
                .folder_advertisements
                .get_mut(&entity)
                .unwrap()
                .get_mut(&anchor.scope.device)
                .unwrap()
                .state = ExportState::Active;
            let rejected = validate_persisted_stop(&reopened, &state, &anchor).is_err();
            *state
                .folder_advertisements
                .get_mut(&entity)
                .unwrap()
                .get_mut(&anchor.scope.device)
                .unwrap() = previous;
            check(
                rejected,
                "otherwise eligible recovery accepted a current/saved descriptor mismatch",
            )?;
            validate_context(&reopened, &state, &review.owner, &anchor)?;
            validate_persisted_stop(&reopened, &state, &anchor)?;
        }
        let mut recovery = review.into_empty_upload_recovery(anchor.clone(), &ledger);
        let exercise: Result<()> = async {
            recovery
                .inspect()
                .await
                .map_err(|error| format!("cold inspection: {error}"))?;
            check(
                recovery.pending_retirement().is_none(),
                "fixture unexpectedly had a retirement intent",
            )?;
            let record = Retirement {
                version: 1,
                operation: "3".repeat(32),
                anchor: anchor.clone(),
                phase: RetirementPhase::Prepared,
            };
            value["host_upload"]["local_retirement"] =
                serde_json::to_value(&record).map_err(|error| error.to_string())?;
            let digest = save(&cold_ledger, &value)?;
            let prepared = ledger.prepare_retirement(&record, &digest)?;
            let mut storage = recovery.retire(prepared).await?;
            recovery.validate_current().await?;
            check(
                !selected.join(&anchor.staging_name).exists(),
                "real empty private stage remains",
            )?;
            let mut finished = storage.retirement().clone();
            finished.phase = RetirementPhase::CompletedLocal;
            value["host_upload"]["local_retirement"] =
                serde_json::to_value(&finished).map_err(|error| error.to_string())?;
            value["host_upload"]["retired"] = serde_json::Value::Bool(true);
            let digest = save(&cold_ledger, &value)?;
            let proof = ledger.complete_retirement(&mut storage, &digest)?;
            check(
                proof.retirement() == &finished,
                "typed completion changed original intent",
            )?;
            check(
                reopened.pending_folder_withdrawals(APP).await? == pending,
                "local cleanup cleared or rewrote notification debt",
            )?;
            check(
                std::fs::read(selected.join("sentinel.txt")).map_err(|error| error.to_string())?
                    == b"preserve this destination",
                "local cleanup touched destination bytes",
            )?;
            Ok(())
        }
        .await;
        let closed = recovery.close().await;
        check(
            closed.owner.can_release_current_owner(),
            "new recovery owner failed actual close",
        )?;
        // Closure is only owner lifecycle; completion above required a separate
        // actual storage result and exact durable Completed journal proof.
        exercise
    }
    .await;
    let registry_join = reopened.folder_linux.join().await;
    let backend_join = reopened.backends.shutdown().await;
    drop(reopened);
    completed.unwrap();
    registry_join.unwrap();
    backend_join.unwrap();
}
