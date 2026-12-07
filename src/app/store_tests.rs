use super::*;
use centeral_sdk::protocol::AppRecord;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "centeral-app-removal-{}-{}",
            std::process::id(),
            hex::encode(rand::random::<[u8; 16]>())
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn open(&self) -> Store {
        Store::open(self.0.clone(), "a".repeat(64), "example.app".into()).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn binding() -> AppRegistrationBinding {
    AppRegistrationBinding {
        account_public_key: "a".repeat(64),
        provider_instance: "b".repeat(32),
        app: AppRecord {
            id: "example.app".into(),
            display_name: " Example app ".into(),
            protocols: vec!["second.v1".into(), "first.v1".into()],
        },
        registration_revision: "opaque/registration:1".into(),
    }
}
fn terminal(intent: &Intent) -> AppUnregisterOperationRecord {
    AppUnregisterOperationRecord {
        operation_id: intent.operation_id.clone(),
        expected: intent.binding.clone(),
        decision_provider_instance: intent.binding.provider_instance.clone(),
        outcome: AppUnregisterOutcome::Applied,
        closure_basis: None,
    }
}
fn finish(store: &Store, intent: &Intent) -> TerminalReceipt {
    store.record_terminal(terminal(intent)).unwrap();
    store
        .mark_retirement_requested(&intent.operation_id)
        .unwrap();
    store
        .finish_retired(&intent.operation_id, RetirementEvidence::Acknowledged)
        .unwrap()
}
fn temporary(store: &Store, state: &State) {
    let path = store.lock().unwrap().directory.join("state.next");
    let mut file = File::create(path).unwrap();
    file.write_all(&encoded(state).unwrap()).unwrap();
    file.sync_all().unwrap();
}

#[test]
fn exclusive_owner_is_retained_by_clones_until_last_handle_drops() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let clone = store.clone();
    assert!(Store::open(fixture.0.clone(), "a".repeat(64), "example.app".into()).is_err());
    drop(store);
    assert!(Store::open(fixture.0.clone(), "a".repeat(64), "example.app".into()).is_err());
    drop(clone);
    let _released = fixture.open();
}

#[test]
fn pending_binding_is_exact_and_duplicate_allocation_never_rebinds() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let original = binding();
    let intent = store.allocate(original.clone()).unwrap();
    assert_eq!(intent.binding, original);
    assert!(!intent.dispatch_requested);
    assert!(store.allocate(original).is_err());
    let mut newer = binding();
    newer.registration_revision = "newer".into();
    assert!(store.allocate(newer).is_err());
    assert_eq!(store.pending().unwrap(), Some(intent.clone()));
    drop(store);
    assert_eq!(fixture.open().pending().unwrap(), Some(intent));
}

#[test]
fn dispatch_intent_survives_interrupted_write_without_claiming_delivery() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let intent = store.allocate(binding()).unwrap();
    let mut next = store.lock().unwrap().state.clone();
    next.pending.as_mut().unwrap().dispatch_requested = true;
    temporary(&store, &next);
    store.reconcile().unwrap();
    let saved = store.pending().unwrap().unwrap();
    assert_eq!(saved.operation_id, intent.operation_id);
    assert!(saved.dispatch_requested);
    assert!(saved.terminal.is_none());
    assert!(!store.lock().unwrap().directory.join("state.next").exists());
}

#[test]
fn failed_atomic_write_preserves_corruption_and_blocks_allocation_until_reconciled() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let intent = store.allocate(binding()).unwrap();
    let directory = store.lock().unwrap().directory.clone();
    let original = std::fs::read(directory.join("state.json")).unwrap();
    std::fs::write(directory.join("state.next"), b"{unfinished").unwrap();
    assert!(store.mark_dispatch_requested(&intent.operation_id).is_err());
    assert!(store.pending().is_err());
    assert!(store.reconcile().is_err());
    assert_eq!(
        std::fs::read(directory.join("state.next")).unwrap(),
        b"{unfinished"
    );
    assert_eq!(
        std::fs::read(directory.join("state.json")).unwrap(),
        original
    );
    // Only the test removes its injected malformed file; the store never does.
    std::fs::remove_file(directory.join("state.next")).unwrap();
    store.reconcile().unwrap();
    assert_eq!(store.pending().unwrap(), Some(intent));
}

#[test]
fn operation_binding_and_original_applied_decision_are_checked_before_recording() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let intent = store.allocate(binding()).unwrap();
    let valid = terminal(&intent);
    let mut wrong = valid.clone();
    wrong.operation_id.sequence += 1;
    assert!(store.record_terminal(wrong).is_err());
    let mut wrong = valid.clone();
    wrong.expected.registration_revision.push('x');
    assert!(store.record_terminal(wrong).is_err());
    let mut wrong = valid.clone();
    wrong.decision_provider_instance = "d".repeat(32);
    assert!(store.record_terminal(wrong).is_err());
    assert!(store.pending().unwrap().unwrap().terminal.is_none());
    store.record_terminal(valid.clone()).unwrap();
    assert_eq!(store.pending().unwrap().unwrap().terminal, Some(valid));
}

#[test]
fn new_provider_rejection_is_retained_and_only_matching_closure_basis_can_upgrade_it() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let intent = store.allocate(binding()).unwrap();
    let mut rejected = terminal(&intent);
    rejected.decision_provider_instance = "d".repeat(32);
    rejected.outcome = AppUnregisterOutcome::Rejected {
        reason: AppUnregisterRejection::ProviderChanged,
    };
    store.record_terminal(rejected.clone()).unwrap();
    let mut wrong = rejected.clone();
    wrong.closure_basis = Some(AppUnregisterClosureBasis::JoinedOriginalProvider {
        provider_instance: "e".repeat(32),
        retirement_id: 1,
    });
    assert!(store.record_terminal(wrong).is_err());
    let mut upgraded = rejected.clone();
    upgraded.closure_basis = Some(AppUnregisterClosureBasis::JoinedOriginalProvider {
        provider_instance: intent.binding.provider_instance.clone(),
        retirement_id: 9,
    });
    store.record_terminal(upgraded.clone()).unwrap();
    assert!(store.record_terminal(rejected).is_err());
    assert_eq!(store.pending().unwrap().unwrap().terminal, Some(upgraded));
}

#[test]
fn terminal_and_retirement_dispatch_are_required_before_releasing_pending_intent() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let intent = store.allocate(binding()).unwrap();
    assert!(
        store
            .finish_retired(&intent.operation_id, RetirementEvidence::Acknowledged)
            .is_err()
    );
    assert!(
        store
            .mark_retirement_requested(&intent.operation_id)
            .is_err()
    );
    store.record_terminal(terminal(&intent)).unwrap();
    assert!(
        store
            .finish_retired(&intent.operation_id, RetirementEvidence::ObservedBarrier)
            .is_err()
    );
    store
        .mark_retirement_requested(&intent.operation_id)
        .unwrap();
    let receipt = store
        .finish_retired(&intent.operation_id, RetirementEvidence::ObservedBarrier)
        .unwrap();
    assert_eq!(receipt.intent.operation_id, intent.operation_id);
    assert!(store.pending().unwrap().is_none());
}

#[test]
fn lost_local_terminal_reply_reopens_same_receipt_and_namespace() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let intent = store.allocate(binding()).unwrap();
    store.mark_dispatch_requested(&intent.operation_id).unwrap();
    let receipt = finish(&store, &intent);
    drop(store);
    let reopened = fixture.open();
    assert!(reopened.pending().unwrap().is_none());
    assert_eq!(reopened.last_terminal().unwrap(), Some(receipt.clone()));
    assert_eq!(
        reopened
            .finish_retired(&intent.operation_id, RetirementEvidence::ObservedBarrier)
            .unwrap(),
        receipt
    );
    let mut explicit_new_registration = binding();
    explicit_new_registration.registration_revision = "registration:2".into();
    let next = reopened.allocate(explicit_new_registration).unwrap();
    assert_eq!(next.operation_id.namespace, intent.operation_id.namespace);
    assert_eq!(next.operation_id.sequence, intent.operation_id.sequence + 1);
    assert_eq!(
        reopened
            .last_terminal()
            .unwrap()
            .unwrap()
            .intent
            .operation_id,
        intent.operation_id
    );
}

#[test]
fn terminal_receipt_and_pending_clear_recover_as_one_atomic_successor() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let intent = store.allocate(binding()).unwrap();
    store.record_terminal(terminal(&intent)).unwrap();
    store
        .mark_retirement_requested(&intent.operation_id)
        .unwrap();
    let mut next = store.lock().unwrap().state.clone();
    let saved = next.pending.take().unwrap();
    next.retired_through = saved.operation_id.sequence;
    next.last_terminal = Some(TerminalReceipt {
        intent: saved,
        retirement: RetirementEvidence::Acknowledged,
    });
    temporary(&store, &next);
    drop(store);
    let recovered = fixture.open();
    assert!(recovered.pending().unwrap().is_none());
    assert_eq!(recovered.last_terminal().unwrap(), next.last_terminal);
}

#[test]
fn maximum_valid_escaped_registration_fits_prospective_terminal_bound() {
    let fixture = Fixture::new();
    let mut large = binding();
    large.app.id = "\u{0001}".repeat(1024);
    large.app.display_name = format!("x{}", "\u{0001}".repeat(255));
    large.app.protocols = vec!["\"".repeat(255); 64];
    large.registration_revision = "\u{0001}".repeat(256);
    large.validate_for(&large.app.id).unwrap();
    let store = Store::open(
        fixture.0.clone(),
        large.account_public_key.clone(),
        large.app.id.clone(),
    )
    .unwrap();
    let first = store.allocate(large.clone()).unwrap();
    store.mark_dispatch_requested(&first.operation_id).unwrap();
    finish(&store, &first);
    large.registration_revision = "\u{0002}".repeat(256);
    let next = store.allocate(large).unwrap();
    store.mark_dispatch_requested(&next.operation_id).unwrap();
    store.record_terminal(terminal(&next)).unwrap();
    assert!(encoded(&store.lock().unwrap().state).unwrap().len() <= MAX_BYTES);
}

#[test]
fn missing_committed_history_never_allocates_a_replacement_namespace() {
    let fixture = Fixture::new();
    let store = fixture.open();
    store.allocate(binding()).unwrap();
    let directory = store.lock().unwrap().directory.clone();
    drop(store);
    std::fs::remove_file(directory.join("state.json")).unwrap();
    assert!(Store::open(fixture.0.clone(), "a".repeat(64), "example.app".into()).is_err());
    assert!(!directory.join("state.json").exists());
    assert!(!directory.join("state.next").exists());
}

#[test]
fn discovery_of_missing_workspace_is_empty_without_creating_directories() {
    let fixture = Fixture::new();
    let missing = fixture.0.join("not-created");
    assert!(
        Store::pending_app_ids(&missing, &"a".repeat(64))
            .unwrap()
            .is_empty()
    );
    assert!(!missing.exists());
    assert!(
        Store::pending_app_ids(&fixture.0, &"a".repeat(64))
            .unwrap()
            .is_empty()
    );
    assert!(!fixture.0.join("managed-app-removals").exists());
}

#[test]
fn discovery_finds_pending_removal_without_registration_or_backend() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let intent = store.allocate(binding()).unwrap();
    let directory = store.lock().unwrap().directory.clone();
    let before = std::fs::read(directory.join("state.json")).unwrap();
    // The lock stays held: read-only discovery must not try to take ownership.
    assert_eq!(
        Store::pending_app_ids(&fixture.0, &"a".repeat(64)).unwrap(),
        vec!["example.app"]
    );
    assert_eq!(std::fs::read(directory.join("state.json")).unwrap(), before);
    assert_eq!(store.pending().unwrap(), Some(intent));
    assert!(!directory.join("state.next").exists());
}

#[test]
fn discovery_includes_valid_interrupted_dispatch_without_publishing_it() {
    let fixture = Fixture::new();
    let store = fixture.open();
    store.allocate(binding()).unwrap();
    let directory = store.lock().unwrap().directory.clone();
    let main = std::fs::read(directory.join("state.json")).unwrap();
    let mut next = store.lock().unwrap().state.clone();
    next.pending.as_mut().unwrap().dispatch_requested = true;
    temporary(&store, &next);
    let interrupted = std::fs::read(directory.join("state.next")).unwrap();
    assert_eq!(
        Store::pending_app_ids(&fixture.0, &"a".repeat(64)).unwrap(),
        vec!["example.app"]
    );
    assert_eq!(std::fs::read(directory.join("state.json")).unwrap(), main);
    assert_eq!(
        std::fs::read(directory.join("state.next")).unwrap(),
        interrupted
    );
    assert!(!store.pending().unwrap().unwrap().dispatch_requested);
}

#[test]
fn discovery_keeps_interrupted_terminal_clear_until_owner_reconciles() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let intent = store.allocate(binding()).unwrap();
    store.record_terminal(terminal(&intent)).unwrap();
    store
        .mark_retirement_requested(&intent.operation_id)
        .unwrap();
    let mut next = store.lock().unwrap().state.clone();
    let saved = next.pending.take().unwrap();
    next.retired_through = saved.operation_id.sequence;
    next.last_terminal = Some(TerminalReceipt {
        intent: saved,
        retirement: RetirementEvidence::ObservedBarrier,
    });
    temporary(&store, &next);
    assert_eq!(
        Store::pending_app_ids(&fixture.0, &"a".repeat(64)).unwrap(),
        vec!["example.app"]
    );
    assert!(store.pending().unwrap().is_some());
    store.reconcile().unwrap();
    assert!(
        Store::pending_app_ids(&fixture.0, &"a".repeat(64))
            .unwrap()
            .is_empty()
    );
    assert_eq!(store.last_terminal().unwrap(), next.last_terminal);
}

#[test]
fn discovery_rejects_conflicting_and_malformed_interrupted_records_without_erasing_them() {
    let fixture = Fixture::new();
    let store = fixture.open();
    store.allocate(binding()).unwrap();
    let directory = store.lock().unwrap().directory.clone();
    let main = std::fs::read(directory.join("state.json")).unwrap();
    let mut next = store.lock().unwrap().state.clone();
    next.namespace = "f".repeat(32);
    next.pending.as_mut().unwrap().operation_id.namespace = next.namespace.clone();
    temporary(&store, &next);
    let conflicting = std::fs::read(directory.join("state.next")).unwrap();
    assert!(Store::pending_app_ids(&fixture.0, &"a".repeat(64)).is_err());
    assert_eq!(
        std::fs::read(directory.join("state.next")).unwrap(),
        conflicting
    );
    // Only this fixture overwrites its injected conflict with an injected torn write.
    std::fs::write(directory.join("state.next"), b"{interrupted").unwrap();
    assert!(Store::pending_app_ids(&fixture.0, &"a".repeat(64)).is_err());
    assert_eq!(
        std::fs::read(directory.join("state.next")).unwrap(),
        b"{interrupted"
    );
    assert_eq!(std::fs::read(directory.join("state.json")).unwrap(), main);
}

#[test]
fn discovery_is_account_scoped_and_checks_hashed_application_identity() {
    let fixture = Fixture::new();
    let store = fixture.open();
    store.allocate(binding()).unwrap();
    let other = Store::open(fixture.0.clone(), "c".repeat(64), "other.app".into()).unwrap();
    let other_directory = other.lock().unwrap().directory.clone();
    std::fs::write(
        other_directory.join("state.next"),
        b"{other-account-uncertain",
    )
    .unwrap();
    assert_eq!(
        Store::pending_app_ids(&fixture.0, &"a".repeat(64)).unwrap(),
        vec!["example.app"]
    );
    assert!(Store::pending_app_ids(&fixture.0, &"c".repeat(64)).is_err());
    let directory = store.lock().unwrap().directory.clone();
    let wrong_directory = directory
        .parent()
        .unwrap()
        .join(app_component("different.app"));
    std::fs::create_dir(&wrong_directory).unwrap();
    std::fs::copy(
        directory.join("state.json"),
        wrong_directory.join("state.json"),
    )
    .unwrap();
    assert!(Store::pending_app_ids(&fixture.0, &"a".repeat(64)).is_err());
}

#[test]
fn discovery_rejects_missing_committed_history_with_noninitial_interrupted_work() {
    let fixture = Fixture::new();
    let store = fixture.open();
    store.allocate(binding()).unwrap();
    let directory = store.lock().unwrap().directory.clone();
    let next = store.lock().unwrap().state.clone();
    temporary(&store, &next);
    std::fs::remove_file(directory.join("state.json")).unwrap();
    let before = std::fs::read(directory.join("state.next")).unwrap();
    assert!(Store::pending_app_ids(&fixture.0, &"a".repeat(64)).is_err());
    assert_eq!(std::fs::read(directory.join("state.next")).unwrap(), before);
    assert!(!directory.join("state.json").exists());
}

#[cfg(unix)]
#[test]
fn discovery_rejects_symlink_workspace_and_canonical_app_directory() {
    let fixture = Fixture::new();
    let alias = fixture.0.join("workspace-alias");
    std::os::unix::fs::symlink(&fixture.0, &alias).unwrap();
    assert!(Store::pending_app_ids(&alias, &"a".repeat(64)).is_err());
    let store = fixture.open();
    let directory = store.lock().unwrap().directory.clone();
    let alias = directory.parent().unwrap().join(app_component("alias.app"));
    std::os::unix::fs::symlink(&directory, &alias).unwrap();
    assert!(Store::pending_app_ids(&fixture.0, &"a".repeat(64)).is_err());
}

#[test]
fn publication_creates_then_replaces_owned_state_and_preserves_exact_namespace() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let namespace = store.lock().unwrap().state.namespace.clone();
    let intent = store.allocate(binding()).unwrap();
    store.mark_dispatch_requested(&intent.operation_id).unwrap();
    drop(store);
    let recovered = fixture.open();
    assert_eq!(recovered.lock().unwrap().state.namespace, namespace);
    let saved = recovered.pending().unwrap().unwrap();
    assert_eq!(saved.operation_id, intent.operation_id);
    assert!(saved.dispatch_requested);
    let directory = recovered.lock().unwrap().directory.clone();
    assert!(!directory.join("state.next").exists());
    assert_eq!(
        read_state(&directory.join("state.json")).unwrap().pending,
        Some(saved)
    );
}

#[test]
fn failed_publication_keeps_staged_bytes_and_existing_destination() {
    let fixture = Fixture::new();
    let temporary = fixture.0.join("state.next");
    let destination = fixture.0.join("state.json");
    std::fs::write(&temporary, b"owned staged bytes").unwrap();
    sync_owned_file(&temporary).unwrap();
    std::fs::create_dir(&destination).unwrap();
    assert!(publish_state(&temporary, &destination).is_err());
    assert!(destination.is_dir());
    assert_eq!(std::fs::read(&temporary).unwrap(), b"owned staged bytes");
}
