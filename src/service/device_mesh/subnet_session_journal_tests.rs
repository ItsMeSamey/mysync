use super::super::{DIRECTORY, Fault};
use super::*;
use std::os::unix::fs::MetadataExt;
fn identity(path: &std::path::Path) -> (u64, u64) {
    let s = std::fs::metadata(path).unwrap();
    (s.dev(), s.ino())
}
fn context() -> Context {
    Context {
        provider: "a".repeat(32),
        epoch: 0,
        generation: 1,
        book_revision: 2,
        checkpoint_revision: 3,
        registration: registration(),
        consumer: true,
        terms: SessionTerms {
            account: [1; 32],
            router: [3; 32],
            consumer: [2; 32],
            consumer_address: "100.64.1.2".parse().unwrap(),
            prefix: "192.168.50.0/24".parse().unwrap(),
            grant_revision: 4,
            publication_revision: 5,
            expires_at_ms: 10,
        },
    }
}
fn setup() -> (tempfile::TempDir, Store, Journal) {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::create(root.path(), [1; 32], identity(root.path())).unwrap();
    assert_eq!(store.subnet_sessions([2; 32]).unwrap(), None);
    assert!(!root.path().join(DIRECTORY).join(STATE).exists());
    let journal = store.initialize_subnet_sessions([2; 32]).unwrap();
    (root, store, journal)
}
#[test]
fn normal_absence_recovery_does_not_create_debt_but_partial_stage_remains_blocked() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::create(root.path(), [1; 32], identity(root.path())).unwrap();
    let directory = root.path().join(DIRECTORY);
    let checkpoint = std::fs::read(directory.join("checkpoint.json")).unwrap();
    for _ in 0..2 {
        store.recover_subnet_sessions([2; 32]).unwrap();
        assert_eq!(store.subnet_sessions([2; 32]).unwrap(), None);
        assert!(!store.subnet_sessions_pending && store.subnet_sessions_expected.is_none());
        assert!(!directory.join(STATE).exists() && !directory.join(NEXT).exists());
    }
    assert_eq!(
        std::fs::read(directory.join("checkpoint.json")).unwrap(),
        checkpoint
    );
    std::fs::write(directory.join(NEXT), b"partial original stage").unwrap();
    assert!(store.recover_subnet_sessions([2; 32]).is_err());
    assert!(store.subnet_sessions_pending);
    std::fs::remove_file(directory.join(NEXT)).unwrap();
    assert!(store.recover_subnet_sessions([2; 32]).is_err());
    assert!(store.subnet_sessions([2; 32]).is_err());
    assert!(store.release_after_subnet_sessions([2; 32]).is_err());
}
#[test]
fn original_namespace_survives_sixty_six_retirements_without_reusing_an_operation() {
    let (root, mut store, mut old) = setup();
    let original_book = std::fs::read(root.path().join(DIRECTORY).join("checkpoint.json")).unwrap();
    let namespace = old.namespace.clone();
    for sequence in 1..=66 {
        let mut next = old.clone();
        let allocated = next.allocate(context()).unwrap();
        assert_eq!(allocated.operation.namespace, namespace);
        assert_eq!(allocated.operation.sequence, sequence);
        store
            .save_subnet_sessions([2; 32], Some(&old), &next)
            .unwrap();
        old = next;
        let mut next = old.clone();
        let entered = next.enter(&allocated).unwrap();
        store
            .save_subnet_sessions([2; 32], Some(&old), &next)
            .unwrap();
        old = next;
        let mut next = old.clone();
        let bound = next
            .bind_session(&entered, format!("original-{sequence}"))
            .unwrap();
        store
            .save_subnet_sessions([2; 32], Some(&old), &next)
            .unwrap();
        old = next;
        let mut next = old.clone();
        next.mark_terminal(&bound).unwrap();
        store
            .save_subnet_sessions([2; 32], Some(&old), &next)
            .unwrap();
        old = next;
        let (actual_namespace, through) = old.retirement_prefix().unwrap();
        assert_eq!(actual_namespace, namespace);
        let mut next = old.clone();
        next.acknowledge_retirement(through).unwrap();
        store
            .save_subnet_sessions([2; 32], Some(&old), &next)
            .unwrap();
        old = next;
        assert!(old.is_retired(&allocated.operation));
        assert!(!old.is_retired(&SessionOperationId {
            namespace: "b".repeat(32),
            sequence
        }));
        assert!(!old.is_retired(&SessionOperationId {
            namespace: namespace.clone(),
            sequence: sequence + 1
        }));
    }
    assert_eq!(old.sequence, 66);
    assert_eq!(old.retired, 66);
    assert!(old.records.is_empty());
    assert_eq!(
        std::fs::read(root.path().join(DIRECTORY).join("checkpoint.json")).unwrap(),
        original_book
    );
}
#[test]
fn reopen_preserves_expired_entered_intent_and_rejects_replacement_or_skipped_transition() {
    let (root, mut store, old) = setup();
    let mut allocated = old.clone();
    let intent = allocated.allocate(context()).unwrap();
    store
        .save_subnet_sessions([2; 32], Some(&old), &allocated)
        .unwrap();
    let mut entered = allocated.clone();
    let original = entered.enter(&intent).unwrap();
    store
        .save_subnet_sessions([2; 32], Some(&allocated), &entered)
        .unwrap();
    drop(store);
    let mut reopened = Store::open(root.path(), [1; 32], identity(root.path())).unwrap();
    let actual = reopened.subnet_sessions([2; 32]).unwrap().unwrap();
    assert_eq!(actual, entered);
    assert_eq!(actual.records().next().unwrap(), &original);
    let mut duplicate = actual.clone();
    assert!(duplicate.allocate(context()).is_err());
    let mut changed = actual.clone();
    changed
        .records
        .get_mut(&original.operation.sequence)
        .unwrap()
        .context
        .terms
        .grant_revision += 1;
    assert!(
        reopened
            .save_subnet_sessions([2; 32], Some(&actual), &changed)
            .is_err()
    );
    let mut skipped = actual.clone();
    let bound = skipped
        .bind_session(&original, "same-owned-session".into())
        .unwrap();
    skipped.mark_terminal(&bound).unwrap();
    assert!(
        reopened
            .save_subnet_sessions([2; 32], Some(&actual), &skipped)
            .is_err()
    );
    assert_eq!(reopened.subnet_sessions([2; 32]).unwrap(), Some(actual));
}
#[test]
fn uncertain_rename_never_accepts_missing_or_rolled_back_original_outcome() {
    for remove in [false, true] {
        let (root, mut store, old) = setup();
        let path = root.path().join(DIRECTORY).join(STATE);
        let previous = std::fs::read(&path).unwrap();
        let mut next = old.clone();
        next.allocate(context()).unwrap();
        store.fault = Some(Fault::AfterRename);
        assert!(
            store
                .save_subnet_sessions([2; 32], Some(&old), &next)
                .is_err()
        );
        if remove {
            std::fs::remove_file(&path).unwrap();
        } else {
            std::fs::write(&path, &previous).unwrap();
        }
        assert!(store.recover_subnet_sessions([2; 32]).is_err());
        assert!(store.subnet_sessions([2; 32]).is_err());
        assert!(store.subnet_sessions_pending && store.subnet_sessions_expected.is_some());
    }
}
#[test]
fn staged_original_intent_recovery_preserves_identity_and_rejects_changed_registration() {
    let (root, mut store, old) = setup();
    let mut next = old.clone();
    let original = next.allocate(context()).unwrap();
    store.fault = Some(Fault::BeforeRename);
    assert!(
        store
            .save_subnet_sessions([2; 32], Some(&old), &next)
            .is_err()
    );
    assert!(store.subnet_sessions([2; 32]).is_err());
    store.recover_subnet_sessions([2; 32]).unwrap();
    assert_eq!(store.subnet_sessions([2; 32]).unwrap(), Some(next.clone()));
    let bytes = std::fs::read(root.path().join(DIRECTORY).join(STATE)).unwrap();
    let mut staged: Staged = serde_json::from_slice(&bytes).unwrap();
    staged
        .journal
        .records
        .get_mut(&original.operation.sequence)
        .unwrap()
        .context
        .registration
        .protocols = vec!["centeral.mesh.ip.v1".into()];
    assert!(
        store
            .decode_subnet_sessions(&serde_json::to_vec(&staged).unwrap(), [2; 32])
            .is_err()
    );
    assert!(store.decode_subnet_sessions(&bytes, [9; 32]).is_err());
    assert_eq!(store.subnet_sessions([2; 32]).unwrap(), Some(next));
}

#[test]
fn reopened_native_entry_cannot_be_retired_without_original_join_evidence() {
    let (root, mut store, mut old) = setup();
    let mut next = old.clone();
    let allocated = next.allocate(context()).unwrap();
    store
        .save_subnet_sessions([2; 32], Some(&old), &next)
        .unwrap();
    old = next;
    let mut next = old.clone();
    let entered = next.enter(&allocated).unwrap();
    store
        .save_subnet_sessions([2; 32], Some(&old), &next)
        .unwrap();
    old = next;
    let mut next = old.clone();
    let bound = next
        .bind_session(&entered, "original-native-session".into())
        .unwrap();
    store
        .save_subnet_sessions([2; 32], Some(&old), &next)
        .unwrap();
    old = next;
    assert!(old.clone().mark_native_joined(&bound).is_err());
    let mut next = old.clone();
    let native = next.mark_native_entered(&bound).unwrap();
    store
        .save_subnet_sessions([2; 32], Some(&old), &next)
        .unwrap();
    drop(store);
    let mut reopened = Store::open(root.path(), [1; 32], identity(root.path())).unwrap();
    let original = reopened.subnet_sessions([2; 32]).unwrap().unwrap();
    assert_eq!(original.records().next().unwrap(), &native);
    assert!(reopened.release_after_subnet_sessions([2; 32]).is_err());
    assert!(!reopened.released);
    assert!(original.clone().mark_terminal(&native).is_err());
    assert!(original.retirement_prefix().is_none());
    assert!(
        original
            .clone()
            .acknowledge_retirement(native.operation.sequence)
            .is_err()
    );
    let mut forged = original.clone();
    forged
        .records
        .get_mut(&native.operation.sequence)
        .unwrap()
        .terminal = true;
    assert!(
        reopened
            .save_subnet_sessions([2; 32], Some(&original), &forged)
            .is_err()
    );
    // The journal cannot mint this proof. Exercise its publication contract once
    // the original owner supplies it: join and terminal must be distinct writes.
    let mut joined = original.clone();
    let joined_intent = joined.mark_native_joined(&native).unwrap();
    let mut skipped = joined.clone();
    skipped.mark_terminal(&joined_intent).unwrap();
    assert!(
        reopened
            .save_subnet_sessions([2; 32], Some(&original), &skipped)
            .is_err()
    );
    reopened
        .save_subnet_sessions([2; 32], Some(&original), &joined)
        .unwrap();
    reopened
        .save_subnet_sessions([2; 32], Some(&joined), &skipped)
        .unwrap();
    assert_eq!(reopened.subnet_sessions([2; 32]).unwrap(), Some(skipped));
}
