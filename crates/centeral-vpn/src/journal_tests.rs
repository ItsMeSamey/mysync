//! Staged own-temporary-files tests. Not executed by the author.
use super::*;
use centeral_sdk::protocol::{SessionTransport, Target};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).unwrap();
        let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let path = std::env::temp_dir().join(format!("centeral-vpn-journal-test-{suffix}"));
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }
    fn journal(&self) -> OwnedAdmissionJournal {
        OwnedAdmissionJournal::open(&self.0).unwrap()
    }
    fn private_file(&self, name: &str, content: &[u8]) {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.0.join(name))
            .unwrap();
        file.write_all(content).unwrap();
        file.sync_all().unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn request() -> Request {
    Request {
        own_account: "a".repeat(64),
        owner_epoch: 7,
        exit_account: "b".repeat(64),
        exit_device: "exact-device".into(),
        access: ExitDestinationPolicy::InternetOnly,
        system_dns: None,
    }
}

#[test]
fn stable_namespace_survives_more_than_provider_namespace_limit_and_reopen() {
    let fixture = Fixture::new();
    let journal = fixture.journal();
    let namespace;
    {
        let mut storage = journal.storage.lock().unwrap();
        let first = storage.allocate(request()).unwrap();
        namespace = first.operation.namespace.clone();
        storage.retired(&first.operation).unwrap();
        for expected in 2..=80 {
            let next = storage.allocate(request()).unwrap();
            assert_eq!(next.operation.namespace, namespace);
            assert_eq!(next.operation.sequence, expected);
            storage.retired(&next.operation).unwrap();
        }
        let first = storage.history(None, 32).unwrap();
        assert_eq!(first.records.len(), 32);
        let second = storage.history(first.next_after.as_deref(), 32).unwrap();
        assert_eq!(second.records.len(), 32);
        let third = storage.history(second.next_after.as_deref(), 32).unwrap();
        assert_eq!(third.records.len(), 16);
        assert!(third.next_after.is_none());
        assert_eq!(third.records.last().unwrap().retired.operation.sequence, 80);
    }
    drop(journal);
    let journal = fixture.journal();
    let next = journal.storage.lock().unwrap().allocate(request()).unwrap();
    assert_eq!(next.operation.namespace, namespace);
    assert_eq!(next.operation.sequence, 81);
}

#[test]
fn crash_before_rename_preserves_exact_reserved_intent_without_new_open_or_sequence() {
    let fixture = Fixture::new();
    let journal = fixture.journal();
    let expected;
    {
        let mut storage = journal.storage.lock().unwrap();
        storage.fail = Some(FailPoint::BeforeRename);
        assert!(matches!(
            storage.allocate(request()),
            Err(JournalError::UncertainWrite)
        ));
        expected = storage
            .transaction()
            .unwrap()
            .unwrap()
            .current
            .pending
            .unwrap();
        assert!(storage.state().unwrap().is_none());
    }
    drop(journal);
    let journal = fixture.journal();
    let mut storage = journal.storage.lock().unwrap();
    assert!(matches!(
        storage.allocate(request()),
        Err(JournalError::PendingIntent)
    ));
    assert_eq!(
        storage.state().unwrap().unwrap().pending.as_ref(),
        Some(&expected)
    );
    assert!(!fixture.0.join(NEXT).exists());
    storage.retired(&expected.operation).unwrap();
    assert_eq!(storage.allocate(request()).unwrap().operation.sequence, 2);
}

#[test]
fn uncertain_rename_blocks_second_allocation_and_preserves_first_namespace() {
    let fixture = Fixture::new();
    let journal = fixture.journal();
    let mut storage = journal.storage.lock().unwrap();
    storage.fail = Some(FailPoint::AfterRename);
    assert!(matches!(
        storage.allocate(request()),
        Err(JournalError::UncertainWrite)
    ));
    let first = storage.state().unwrap().unwrap();
    assert!(matches!(
        storage.allocate(request()),
        Err(JournalError::PendingIntent)
    ));
    assert_eq!(storage.state().unwrap().unwrap(), first);
}

#[test]
fn recovery_requires_temp_file_fsync_before_admission_publication() {
    let fixture = Fixture::new();
    let journal = fixture.journal();
    {
        let mut storage = journal.storage.lock().unwrap();
        storage.fail = Some(FailPoint::AfterWriteBeforeFileSync);
        assert!(matches!(
            storage.allocate(request()),
            Err(JournalError::UncertainWrite)
        ));
        assert!(storage.transaction().unwrap().is_some());
        assert!(storage.state().unwrap().is_none());
    }
    drop(journal);
    let journal = fixture.journal();
    let mut storage = journal.storage.lock().unwrap();
    let expected = storage.transaction().unwrap().unwrap().current;
    storage.fail = Some(FailPoint::BeforeRecoveryFileSync);
    assert_eq!(storage.reconcile(), Err(JournalError::UncertainWrite));
    assert!(storage.state().unwrap().is_none());
    assert!(fixture.0.join(NEXT).exists());
    storage.reconcile().unwrap();
    assert_eq!(storage.state().unwrap().unwrap(), expected);
}

#[test]
fn recovery_requires_retirement_file_fsync_before_clearing_pending() {
    let fixture = Fixture::new();
    let journal = fixture.journal();
    let operation;
    {
        let mut storage = journal.storage.lock().unwrap();
        operation = storage.allocate(request()).unwrap().operation;
        storage.fail = Some(FailPoint::AfterWriteBeforeFileSync);
        assert_eq!(
            storage.retired(&operation),
            Err(JournalError::UncertainWrite)
        );
        assert!(fixture.0.join(RECEIPT_NEXT).exists());
    }
    drop(journal);
    let journal = fixture.journal();
    let mut storage = journal.storage.lock().unwrap();
    storage.fail = Some(FailPoint::BeforeRecoveryFileSync);
    assert_eq!(
        storage.retired(&operation),
        Err(JournalError::UncertainWrite)
    );
    assert!(storage.state().unwrap().unwrap().pending.is_some());
    assert!(!fixture.0.join(receipt_name(&operation)).exists());
    storage.retired(&operation).unwrap();
    assert!(storage.state().unwrap().unwrap().pending.is_none());
    assert!(fixture.0.join(receipt_name(&operation)).exists());
}

#[test]
fn receipt_commits_before_pending_is_cleared_and_retirement_is_idempotent() {
    let fixture = Fixture::new();
    let journal = fixture.journal();
    let mut storage = journal.storage.lock().unwrap();
    let intent = storage.allocate(request()).unwrap();
    storage
        .session_returned(&intent.operation, "session-exact")
        .unwrap();
    storage.fail = Some(FailPoint::AfterReceipt);
    assert_eq!(
        storage.retired(&intent.operation),
        Err(JournalError::UncertainWrite)
    );
    assert!(storage.state().unwrap().unwrap().pending.is_some());
    let receipt = storage
        .receipt_at(&receipt_name(&intent.operation))
        .unwrap()
        .unwrap();
    assert_eq!(receipt.retired.session_id.as_deref(), Some("session-exact"));
    storage.retired(&intent.operation).unwrap();
    storage.retired(&intent.operation).unwrap();
    assert!(storage.state().unwrap().unwrap().pending.is_none());
    assert_eq!(storage.history(None, 64).unwrap().records.len(), 1);
}

#[test]
fn conflicting_operation_session_account_or_epoch_cannot_replace_pending() {
    let fixture = Fixture::new();
    let journal = fixture.journal();
    let mut storage = journal.storage.lock().unwrap();
    let intent = storage.allocate(request()).unwrap();
    storage.session_returned(&intent.operation, "one").unwrap();
    storage.session_returned(&intent.operation, "one").unwrap();
    let before = std::fs::read(fixture.0.join(STATE)).unwrap();
    let mut changed = request();
    changed.owner_epoch += 1;
    changed.own_account = "c".repeat(64);
    assert!(matches!(
        storage.allocate(changed),
        Err(JournalError::PendingIntent)
    ));
    assert_eq!(
        storage.session_returned(&intent.operation, "two"),
        Err(JournalError::ConflictingOperation)
    );
    let wrong = SessionOperationId {
        namespace: intent.operation.namespace,
        sequence: 2,
    };
    assert_eq!(
        storage.retired(&wrong),
        Err(JournalError::ConflictingOperation)
    );
    assert_eq!(std::fs::read(fixture.0.join(STATE)).unwrap(), before);
}

#[test]
fn foreign_files_permissions_symlinks_and_hardlinks_are_preserved() {
    let fixture = Fixture::new();
    fixture.private_file(STATE, b"foreign content");
    assert!(matches!(
        OwnedAdmissionJournal::open(&fixture.0),
        Err(JournalError::ForeignContent)
    ));
    assert_eq!(
        std::fs::read(fixture.0.join(STATE)).unwrap(),
        b"foreign content"
    );
    let fixture = Fixture::new();
    fixture.private_file("foreign", b"keep me");
    symlink("foreign", fixture.0.join(STATE)).unwrap();
    assert!(OwnedAdmissionJournal::open(&fixture.0).is_err());
    assert_eq!(
        std::fs::read(fixture.0.join("foreign")).unwrap(),
        b"keep me"
    );
    let fixture = Fixture::new();
    fixture.private_file(STATE, b"keep hardlink");
    std::fs::hard_link(fixture.0.join(STATE), fixture.0.join("linked")).unwrap();
    assert!(matches!(
        OwnedAdmissionJournal::open(&fixture.0),
        Err(JournalError::ForeignContent)
    ));
    assert_eq!(
        std::fs::read(fixture.0.join("linked")).unwrap(),
        b"keep hardlink"
    );
    let fixture = Fixture::new();
    fixture.private_file(STATE, b"keep mode");
    std::fs::set_permissions(
        fixture.0.join(STATE),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert!(matches!(
        OwnedAdmissionJournal::open(&fixture.0),
        Err(JournalError::ForeignContent)
    ));
    assert_eq!(
        std::fs::metadata(fixture.0.join(STATE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
}

#[test]
fn second_owner_is_rejected_and_directory_symlink_is_not_followed() {
    let fixture = Fixture::new();
    let journal = fixture.journal();
    assert!(matches!(
        OwnedAdmissionJournal::open(&fixture.0),
        Err(JournalError::Busy)
    ));
    let other = Fixture::new();
    symlink(&fixture.0, other.0.join("alias")).unwrap();
    assert!(OwnedAdmissionJournal::open(&other.0.join("alias")).is_err());
    drop(journal);
    assert!(OwnedAdmissionJournal::open(&fixture.0).is_ok());
}

#[test]
fn malformed_partial_write_is_preserved_and_blocks_new_admission() {
    let fixture = Fixture::new();
    fixture.private_file(NEXT, b"{\"format\":");
    assert!(matches!(
        OwnedAdmissionJournal::open(&fixture.0),
        Err(JournalError::ForeignContent)
    ));
    assert_eq!(
        std::fs::read(fixture.0.join(NEXT)).unwrap(),
        b"{\"format\":"
    );
    assert!(!fixture.0.join(STATE).exists());
}

#[test]
fn missing_state_never_resets_namespace_when_retirement_history_exists() {
    let fixture = Fixture::new();
    let journal = fixture.journal();
    let mut storage = journal.storage.lock().unwrap();
    let intent = storage.allocate(request()).unwrap();
    storage.retired(&intent.operation).unwrap();
    // Simulate loss in this test-owned directory only; production code never deletes state.
    std::fs::remove_file(fixture.0.join(STATE)).unwrap();
    assert!(matches!(
        storage.allocate(request()),
        Err(JournalError::ForeignContent)
    ));
    assert_eq!(storage.history(None, 64).unwrap().records.len(), 1);
}

#[test]
fn foreign_retirement_destination_is_never_overwritten() {
    let fixture = Fixture::new();
    let journal = fixture.journal();
    let mut storage = journal.storage.lock().unwrap();
    let intent = storage.allocate(request()).unwrap();
    let name = receipt_name(&intent.operation);
    fixture.private_file(&name, b"foreign receipt");
    assert_eq!(
        storage.retired(&intent.operation),
        Err(JournalError::ForeignContent)
    );
    assert_eq!(
        std::fs::read(fixture.0.join(name)).unwrap(),
        b"foreign receipt"
    );
    assert!(storage.state().unwrap().unwrap().pending.is_some());
}

#[test]
fn invalid_request_has_no_durable_intent_and_file_modes_are_private() {
    let fixture = Fixture::new();
    let journal = fixture.journal();
    let mut storage = journal.storage.lock().unwrap();
    let mut invalid = request();
    invalid.exit_device = "bad\nidentity".into();
    assert!(matches!(
        storage.allocate(invalid),
        Err(JournalError::InvalidInput)
    ));
    assert!(!fixture.0.join(STATE).exists());
    assert!(!fixture.0.join(NEXT).exists());
    let intent = storage.allocate(request()).unwrap();
    storage.retired(&intent.operation).unwrap();
    for name in [
        LOCK.to_owned(),
        STATE.to_owned(),
        receipt_name(&intent.operation),
    ] {
        assert_eq!(
            std::fs::metadata(fixture.0.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o600
        );
    }
}

fn provider_binding() -> ProviderBinding {
    ProviderBinding {
        identity: centeral_sdk::underlay::UnderlayProviderIdentity {
            provider_instance_id: "c".repeat(64),
            provider_generation: 1,
            account_id: request().own_account,
            provider_uid: 1000,
            provider_pid: 4321,
        },
        app_id: "com.smallthingz.centeral.network.qa".into(),
    }
}

#[test]
fn system_dns_pending_record_binds_recovered_metadata_without_upgrading_legacy() {
    use centeral_sdk::vpn::{
        HostAvailability, HostAvailabilityObservation, PROTOCOL, SystemDnsOffer,
    };
    let fixture = Fixture::new();
    let provider = provider_binding();
    let mut request = request();
    let operation = SessionOperationId {
        namespace: "ab".repeat(16),
        sequence: 1,
    };
    let legacy = serde_json::to_value(PendingRecord::from_request(operation, &request)).unwrap();
    assert!(legacy.get("system_dns").is_none());
    assert!(
        serde_json::from_value::<PendingRecord>(legacy)
            .unwrap()
            .intent()
            .request
            .system_dns
            .is_none()
    );

    let report = HostAvailabilityObservation {
        generation: 4,
        availability: HostAvailability::Accepting,
        valid_for_millis: 2_000,
        system_dns: Some(SystemDnsOffer {
            endpoint: "100.103.0.53".parse().unwrap(),
            revision: 17,
        }),
    };
    request.system_dns = SystemDnsReview::observed(
        "local-device",
        &request.exit_account,
        &request.exit_device,
        &report,
    );
    assert!(request.system_dns.is_some());
    {
        let journal = fixture.journal();
        journal
            .storage
            .lock()
            .unwrap()
            .allocate_with_provider(request.clone(), Some(provider.clone()))
            .unwrap();
    }
    let journal = fixture.journal();
    let mut storage = journal.storage.lock().unwrap();
    let pending = storage.state().unwrap().unwrap().pending.unwrap();
    assert_eq!(pending.intent().request.system_dns, request.system_dns);
    let session = SessionRecord {
        id: "exact-system-dns-session".into(),
        owner_app: provider.app_id,
        target: Target::AccountDevice {
            public_key: request.exit_account.clone(),
            device_id: request.exit_device.clone(),
        },
        protocol: PROTOCOL.into(),
        transport: SessionTransport::Datagram,
        status: SessionStatus::Closed,
        metadata: request.session_metadata(),
        created_at: 1,
    };
    let progress = |session| RecoveryProgress {
        session: Some(session),
        ..RecoveryProgress::default()
    };
    for (key, value) in [
        ("vpn_dns_endpoint", "100.103.0.54"),
        ("vpn_dns_revision", "18"),
        ("vpn_dns_mode", "direct"),
    ] {
        let mut mismatched = session.clone();
        mismatched.metadata.insert(key.into(), value.into());
        assert!(
            storage
                .record_recovery(&pending.operation, progress(mismatched))
                .is_err()
        );
    }
    storage
        .record_recovery(&pending.operation, progress(session))
        .unwrap();
}

#[test]
fn bound_admission_persists_provider_and_operation_in_one_transaction() {
    let fixture = Fixture::new();
    let journal = fixture.journal();
    let mut storage = journal.storage.lock().unwrap();
    let provider = provider_binding();
    let intent = storage
        .allocate_with_provider(request(), Some(provider.clone()))
        .unwrap();
    let pending = storage.state().unwrap().unwrap().pending.unwrap();
    assert_eq!(pending.operation, intent.operation);
    assert_eq!(pending.provider, Some(provider));
    assert!(pending.session_id.is_none());
    assert_eq!(pending.recovery, RecoveryProgress::default());
    assert!(!fixture.0.join(NEXT).exists());
}

#[test]
fn interrupted_bound_admission_never_loses_provider_identity_on_reconciliation() {
    let fixture = Fixture::new();
    let journal = fixture.journal();
    let mut storage = journal.storage.lock().unwrap();
    let provider = provider_binding();
    storage.fail = Some(FailPoint::BeforeRename);
    assert!(matches!(
        storage.allocate_with_provider(request(), Some(provider.clone())),
        Err(JournalError::UncertainWrite)
    ));
    let reserved = storage
        .transaction()
        .unwrap()
        .unwrap()
        .current
        .pending
        .unwrap();
    assert_eq!(reserved.provider, Some(provider.clone()));
    storage.reconcile().unwrap();
    let actual = storage.state().unwrap().unwrap().pending.unwrap();
    assert_eq!(actual, reserved);
    assert!(matches!(
        storage.allocate_with_provider(request(), Some(provider)),
        Err(JournalError::PendingIntent)
    ));
}

#[test]
fn legacy_pending_without_binding_remains_readable_and_is_never_upgraded_by_epoch() {
    let fixture = Fixture::new();
    let journal = fixture.journal();
    let mut storage = journal.storage.lock().unwrap();
    let intent = storage.allocate(request()).unwrap();
    let mut old: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.0.join(STATE)).unwrap()).unwrap();
    let pending = old["current"]["pending"].as_object_mut().unwrap();
    pending.remove("provider");
    pending.remove("recovery");
    std::fs::write(fixture.0.join(STATE), serde_json::to_vec(&old).unwrap()).unwrap();
    let preserved = std::fs::read(fixture.0.join(STATE)).unwrap();
    let loaded = storage.state().unwrap().unwrap().pending.unwrap();
    assert!(loaded.provider.is_none());
    assert_eq!(loaded.operation, intent.operation);
    assert_eq!(loaded.recovery, RecoveryProgress::default());
    assert!(matches!(
        storage.record_recovery(&intent.operation, RecoveryProgress::default()),
        Err(JournalError::ConflictingOperation)
    ));
    assert_eq!(std::fs::read(fixture.0.join(STATE)).unwrap(), preserved);
}

#[test]
fn provider_replacement_cannot_rebind_an_existing_operation() {
    let fixture = Fixture::new();
    let journal = fixture.journal();
    let mut storage = journal.storage.lock().unwrap();
    storage
        .allocate_with_provider(request(), Some(provider_binding()))
        .unwrap();
    let previous = storage.state().unwrap().unwrap();
    let mut current = previous.clone();
    current
        .pending
        .as_mut()
        .unwrap()
        .provider
        .as_mut()
        .unwrap()
        .identity
        .provider_instance_id = "d".repeat(64);
    let attempted = StateWrite {
        format: FORMAT.into(),
        uid: storage.uid,
        previous: Some(previous),
        current,
    };
    assert_eq!(
        storage.validate_transition(&attempted),
        Err(JournalError::ConflictingOperation)
    );
    assert!(!fixture.0.join(NEXT).exists());
}

#[test]
fn recovery_session_identity_is_immutable_and_terminal_status_cannot_regress() {
    let fixture = Fixture::new();
    let journal = fixture.journal();
    let mut storage = journal.storage.lock().unwrap();
    let provider = provider_binding();
    let intent = storage
        .allocate_with_provider(request(), Some(provider.clone()))
        .unwrap();
    let session = SessionRecord {
        id: "owned-session".into(),
        owner_app: provider.app_id,
        target: Target::AccountDevice {
            public_key: request().exit_account,
            device_id: request().exit_device,
        },
        protocol: centeral_sdk::vpn::PROTOCOL.into(),
        transport: SessionTransport::Datagram,
        status: SessionStatus::Closed,
        metadata: Default::default(),
        created_at: 123,
    };
    let progress = RecoveryProgress {
        session: Some(session),
        ..RecoveryProgress::default()
    };
    storage
        .record_recovery(&intent.operation, progress.clone())
        .unwrap();
    let saved = std::fs::read(fixture.0.join(STATE)).unwrap();
    let mut different = progress.clone();
    different.session.as_mut().unwrap().created_at += 1;
    assert!(
        storage
            .record_recovery(&intent.operation, different)
            .is_err()
    );
    let mut regressed = progress;
    regressed.session.as_mut().unwrap().status = SessionStatus::Open;
    assert!(
        storage
            .record_recovery(&intent.operation, regressed)
            .is_err()
    );
    assert_eq!(std::fs::read(fixture.0.join(STATE)).unwrap(), saved);
}

#[test]
fn recovery_barriers_survive_retirement_receipt_without_claiming_child_wait() {
    let fixture = Fixture::new();
    let journal = fixture.journal();
    let mut storage = journal.storage.lock().unwrap();
    let intent = storage
        .allocate_with_provider(request(), Some(provider_binding()))
        .unwrap();
    // Synthetic barrier observations exercise only durable receipt semantics.
    let progress = RecoveryProgress {
        underlay_retired_through: Some(intent.operation.sequence),
        session_retired: Some(SessionRetirementEvidence::ObservedBarrier),
        ..RecoveryProgress::default()
    };
    storage
        .record_recovery(&intent.operation, progress.clone())
        .unwrap();
    storage.retired(&intent.operation).unwrap();
    let receipt = storage
        .receipt_at(&receipt_name(&intent.operation))
        .unwrap()
        .unwrap();
    assert_eq!(receipt.retired.recovery, progress);
    assert!(receipt.retired.recovery.admission_closed(&intent.operation));
    assert!(receipt.retired.recovery.underlay.is_none());
    assert!(storage.state().unwrap().unwrap().pending.is_none());
}
