use super::*;
use centeral_sdk::{
    managed_sync::{
        ManagedFolderDescriptor, ManagedSyncIntent, ManagedSyncOperationId, ManagedSyncStatus,
    },
    protocol::{ResourceKey, ResourceKind, ResourceRecord},
};
use std::collections::BTreeMap;

pub(super) fn record(root: &Path) -> StoredAttachment {
    let account = "b".repeat(64);
    let set_id = "a".repeat(32);
    let id = StoreId::try_from("c".repeat(32)).unwrap();
    let app = "org.example.browser";
    let bundle = [
        ("files", ResourceKind::Hyperdrive),
        ("manifest", ResourceKind::KeyValue),
        ("entries", ResourceKind::AppendOnlyLog),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (suffix, kind))| ResourceRecord {
        key: ResourceKey {
            app_id: app.into(),
            resource_id: format!("sync/{set_id}/{suffix}"),
        },
        display_name: suffix.into(),
        kind,
        public_key: format!("{index:064x}"),
        metadata: BTreeMap::from([
            ("centeralsync.set_id".into(), set_id.clone()),
            ("centeralsync.alpha".into(), "true".into()),
        ]),
    })
    .collect();
    StoredAttachment {
        view: Attachment {
            id: id.as_str().into(),
            revision: 1,
            account_id: account.clone(),
            application_id: app.into(),
            application_name: "Browser".into(),
            sync_point_id: set_id.clone(),
            local_root: root.into(),
            mode: centeralsync_core::SyncMode::ReceiveOnly,
            enabled: true,
            stopped: false,
            needs_review: false,
            set: None,
            last_result: None,
            last_completed_sync_ms: None,
        },
        store_id: id.clone(),
        root: RootProof::open_existing(root).unwrap().snapshot().clone(),
        approval: ManagedSyncRequestRecord {
            app_id: app.into(),
            operation_id: ManagedSyncOperationId {
                namespace: "d".repeat(32),
                sequence: 1,
            },
            intent: ManagedSyncIntent {
                expected_account: account,
                descriptor: ManagedFolderDescriptor::CenteralSyncV1 {
                    set_id,
                    name: "Browser files".into(),
                },
                expected_bundle: bundle,
                suggested_name: "Browser files".into(),
            },
            revision: 1,
            status: ManagedSyncStatus::Approved,
            attachment_id: Some(id.as_str().into()),
            selected_mode: Some(ManagedSyncMode::ReceiveOnly),
        },
        engine_approval: None,
        in_flight: None,
        completed_cycle: None,
    }
}

#[test]
fn registry_retains_unknown_work_across_restart_without_touching_native_store() {
    let temp = tempfile::tempdir().unwrap();
    let private = temp.path().join("centeral");
    let root = temp.path().join("folder");
    std::fs::create_dir_all(&private).unwrap();
    std::fs::create_dir(&root).unwrap();
    let native = private.join("native-sync");
    std::fs::create_dir(&native).unwrap();
    std::fs::write(native.join("config.json"), b"retained native bytes").unwrap();
    let mut row = record(&root);
    row.view.last_completed_sync_ms = Some(1_700_000_000_000);
    row.in_flight = Some(ManagedSyncCycleReceipt {
        app_id: row.view.application_id.clone(),
        operation_id: row.approval.operation_id.clone(),
        account: row.view.account_id.clone(),
        approval_revision: row.view.revision,
        selected_mode: sdk_mode(row.view.mode),
        attachment_id: row.view.id.clone(),
        provider_instance: "e".repeat(32),
        nonce: "f".repeat(32),
    });
    row.view.needs_review = true;
    let registry = Registry::open(&private).unwrap();
    registry
        .save(&RegistryData {
            version: 1,
            approvals: vec![],
            records: vec![row.clone()],
        })
        .unwrap();
    drop(registry);
    let registry = Registry::open(&private).unwrap();
    let restored = registry.load().unwrap();
    assert_eq!(restored.records[0].in_flight, row.in_flight);
    assert!(restored.records[0].view.needs_review);
    assert_eq!(
        restored.records[0].view.last_completed_sync_ms,
        row.view.last_completed_sync_ms
    );
    assert_eq!(
        std::fs::read(native.join("config.json")).unwrap(),
        b"retained native bytes"
    );
    assert!(!private.join("managed-sync/stores").exists());
}

#[test]
fn corrupt_or_unknown_registry_is_never_replaced_with_empty_state() {
    let temp = tempfile::tempdir().unwrap();
    let registry = Registry::open(temp.path()).unwrap();
    let target = temp.path().join("managed-sync/attachments.json");
    for content in [
        b"not json".as_slice(),
        br#"{"version":2,"records":[]}"#,
        br#"{"version":1,"records":[],"unexpected":true}"#,
    ] {
        std::fs::write(&target, content).unwrap();
        assert!(registry.load().is_err());
        assert_eq!(std::fs::read(&target).unwrap(), content);
    }
}

#[test]
fn legacy_registry_does_not_infer_completion_from_enabled_state() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("folder");
    std::fs::create_dir(&root).unwrap();
    let registry = Registry::open(temp.path()).unwrap();
    let row = record(&root);
    let mut data = RegistryData {
        version: 1,
        approvals: vec![],
        records: vec![row],
    };
    registry.save(&data).unwrap();
    let target = temp.path().join("managed-sync/attachments.json");
    let mut legacy: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&target).unwrap()).unwrap();
    legacy["records"][0]["view"]
        .as_object_mut()
        .unwrap()
        .remove("last_completed_sync_ms");
    std::fs::write(&target, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let restored = registry.load().unwrap();
    assert!(restored.records[0].view.enabled);
    assert_eq!(restored.records[0].view.last_completed_sync_ms, None);
    data.records[0].view.last_completed_sync_ms = Some(0);
    assert!(registry.save(&data).is_err());
    assert_eq!(
        registry.load().unwrap().records[0]
            .view
            .last_completed_sync_ms,
        None
    );
}

#[test]
fn managed_registry_lock_excludes_a_second_owner() {
    let temp = tempfile::tempdir().unwrap();
    let first = Registry::open(temp.path()).unwrap();
    assert!(Registry::open(temp.path()).is_err());
    drop(first);
    assert!(Registry::open(temp.path()).is_ok());
}

#[test]
fn native_and_managed_ancestry_conflicts_are_rejected_without_creating_a_store() {
    let temp = tempfile::tempdir().unwrap();
    let private = temp.path().join("centeral");
    let root = temp.path().join("folder");
    let child = root.join("child");
    std::fs::create_dir_all(&child).unwrap();
    std::fs::create_dir(&private).unwrap();
    let registry = Registry::open(&private).unwrap();
    let proof = RootProof::open_existing(&child).unwrap();
    assert!(
        registry
            .check_roots(
                &proof,
                &RegistryData::default(),
                std::slice::from_ref(&root),
                None
            )
            .is_err()
    );
    let row = record(&root);
    assert!(
        registry
            .check_roots(
                &proof,
                &RegistryData {
                    version: 1,
                    approvals: vec![],
                    records: vec![row]
                },
                &[],
                None
            )
            .is_err()
    );
    assert!(!private.join("managed-sync/stores").exists());
}

#[test]
fn duplicate_or_mismatched_bundle_records_are_rejected_before_save() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("folder");
    std::fs::create_dir(&root).unwrap();
    let row = record(&root);
    assert!(
        RegistryData {
            version: 1,
            approvals: vec![],
            records: vec![row.clone(), row.clone()]
        }
        .validate()
        .is_err()
    );
    let mut wrong = row;
    wrong.approval.intent.expected_bundle[0].public_key = "not-a-key".into();
    assert!(
        RegistryData {
            version: 1,
            approvals: vec![],
            records: vec![wrong]
        }
        .validate()
        .is_err()
    );
}

#[cfg(unix)]
#[test]
fn registry_rejects_symlinked_storage_and_does_not_change_its_target() {
    let temp = tempfile::tempdir().unwrap();
    let outside = temp.path().join("outside");
    let private = temp.path().join("centeral");
    std::fs::create_dir(&outside).unwrap();
    std::fs::create_dir(&private).unwrap();
    std::os::unix::fs::symlink(&outside, private.join("managed-sync")).unwrap();
    assert!(Registry::open(&private).is_err());
    assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
}

#[test]
fn saved_engine_set_id_must_match_the_approved_bundle() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("folder");
    std::fs::create_dir(&root).unwrap();
    let mut row = record(&root);
    row.engine_approval = Some(row.approval.clone());
    row.view.set = Some(centeralsync_core::SyncSet {
        id: row.view.sync_point_id.clone(),
        name: "Browser files".into(),
        local_root: root,
        account_id: Some(row.view.account_id.clone()),
        group_ids: vec![],
        enabled: true,
        mode: row.view.mode,
        resource_creation_pending: false,
        last_sync_ms: None,
        preserved_copies: vec![],
    });
    let mut data = RegistryData {
        version: 1,
        approvals: vec![],
        records: vec![row],
    };
    assert!(data.validate().is_ok());
    data.records[0].view.set.as_mut().unwrap().id = "9".repeat(32);
    assert!(data.validate().is_err());
}

#[test]
fn stopped_record_cannot_release_a_root_with_unfinished_work() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("folder");
    std::fs::create_dir(&root).unwrap();
    let mut row = record(&root);
    row.view.stopped = true;
    row.view.enabled = false;
    row.view.needs_review = true;
    row.approval.status = ManagedSyncStatus::Stopped;
    row.in_flight = Some(ManagedSyncCycleReceipt {
        app_id: row.view.application_id.clone(),
        operation_id: row.approval.operation_id.clone(),
        account: row.view.account_id.clone(),
        approval_revision: row.view.revision,
        selected_mode: sdk_mode(row.view.mode),
        attachment_id: row.view.id.clone(),
        provider_instance: "e".repeat(32),
        nonce: "f".repeat(32),
    });
    assert!(
        RegistryData {
            version: 1,
            approvals: vec![],
            records: vec![row]
        }
        .validate()
        .is_err()
    );
}

#[test]
fn pending_approval_reloads_the_same_attachment_id_after_unknown_response() {
    let temp = tempfile::tempdir().unwrap();
    let private = temp.path().join("centeral");
    let root = temp.path().join("folder");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&private).unwrap();
    let approved = record(&root);
    let mut request = approved.approval.clone();
    request.status = ManagedSyncStatus::Pending;
    request.attachment_id = None;
    request.selected_mode = None;
    let pending = PendingApproval {
        store_id: approved.store_id.clone(),
        review: LocalReview {
            request,
            root: approved.root.clone(),
            mode: approved.view.mode,
            caller_relinquished: true,
        },
    };
    let registry = Registry::open(&private).unwrap();
    let mut data = RegistryData::default();
    data.approvals.push(pending.clone());
    registry.save(&data).unwrap();
    drop(registry);
    let registry = Registry::open(&private).unwrap();
    let restored = registry.load().unwrap();
    assert_eq!(restored.approvals, vec![pending]);
    assert_eq!(restored.approvals[0].store_id, approved.store_id);
    assert!(!private.join("managed-sync/stores").exists());
}

#[test]
fn completed_receipt_is_a_separate_durable_phase_before_acknowledgment() {
    let temp = tempfile::tempdir().unwrap();
    let private = temp.path().join("centeral");
    let root = temp.path().join("folder");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&private).unwrap();
    let mut row = record(&root);
    row.view.needs_review = true;
    let receipt = ManagedSyncCycleReceipt {
        app_id: row.view.application_id.clone(),
        operation_id: row.approval.operation_id.clone(),
        account: row.view.account_id.clone(),
        approval_revision: row.view.revision,
        selected_mode: sdk_mode(row.view.mode),
        attachment_id: row.view.id.clone(),
        provider_instance: "e".repeat(32),
        nonce: "f".repeat(32),
    };
    row.completed_cycle = Some(receipt.clone());
    let registry = Registry::open(&private).unwrap();
    let mut data = RegistryData {
        version: 1,
        records: vec![row],
        approvals: vec![],
    };
    registry.save(&data).unwrap();
    let loaded = registry.load().unwrap();
    assert_eq!(loaded.records[0].completed_cycle, Some(receipt.clone()));
    assert!(loaded.records[0].in_flight.is_none());
    data.records[0].in_flight = Some(receipt);
    assert!(data.validate().is_err());
}

#[test]
fn report_observation_is_existing_only_and_does_not_take_the_writer_lock() {
    let temp = tempfile::tempdir().unwrap();
    let private = temp.path().join("centeral");
    let directory = private.join("managed-sync");
    let target = directory.join(FILE);
    let lock = directory.join("registry.lock");
    assert!(Registry::observe_existing(&private).is_err());
    assert!(
        !private.exists(),
        "a report must not initialize private storage"
    );
    std::fs::create_dir(&private).unwrap();
    assert!(Registry::observe_existing(&private).is_err());
    assert!(
        !directory.exists(),
        "a report must not create its registry directory"
    );
    std::fs::create_dir(&directory).unwrap();
    assert!(Registry::observe_existing(&private).is_err());
    assert!(
        !target.exists() && !lock.exists(),
        "missing registry is not an empty report or a writer lease"
    );
    for invalid in [
        b"not json".as_slice(),
        br#"{"version":2,"records":[],"approvals":[]}"#,
    ] {
        std::fs::write(&target, invalid).unwrap();
        assert!(Registry::observe_existing(&private).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), invalid);
        assert!(
            !lock.exists(),
            "an invalid observation must not create a lock"
        );
    }

    let root = temp.path().join("folder");
    std::fs::create_dir(&root).unwrap();
    let writer = Registry::open(&private).unwrap();
    let mut data = RegistryData {
        version: 1,
        approvals: vec![],
        records: vec![record(&root)],
    };
    writer.save(&data).unwrap();
    assert!(
        Registry::open(&private).is_err(),
        "the original writer owns the lock"
    );
    let before = std::fs::read(&target).unwrap();
    let lock_before = std::fs::read(&lock).unwrap();
    let names = || {
        let mut names = std::fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    let names_before = names();
    let observed = Registry::observe_existing(&private).unwrap();
    assert_eq!(
        serde_json::to_value(observed).unwrap(),
        serde_json::to_value(&data).unwrap()
    );
    assert_eq!(std::fs::read(&target).unwrap(), before);
    assert_eq!(std::fs::read(&lock).unwrap(), lock_before);
    assert_eq!(
        names(),
        names_before,
        "observation creates no transaction files"
    );
    assert!(
        Registry::open(&private).is_err(),
        "observation must not release the writer lock"
    );

    data.records[0].view.last_result = Some("Owned writer remains usable".into());
    writer.save(&data).unwrap();
    assert_eq!(
        serde_json::to_value(writer.load().unwrap()).unwrap(),
        serde_json::to_value(&data).unwrap()
    );
    assert_eq!(
        serde_json::to_value(Registry::observe_existing(&private).unwrap()).unwrap(),
        serde_json::to_value(&data).unwrap(),
        "the next observation reads the next complete publication"
    );
    drop(writer);
    let next_writer = Registry::open(&private).unwrap();
    assert_eq!(
        serde_json::to_value(next_writer.load().unwrap()).unwrap(),
        serde_json::to_value(data).unwrap()
    );
}
