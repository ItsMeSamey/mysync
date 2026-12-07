//! Actual held-store durability; no helper, session or remote closure is simulated.
use super::*;
use crate::service::device_mesh::store::Fault;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
fn identity(path: &std::path::Path) -> (u64, u64) {
    let metadata = std::fs::metadata(path).unwrap();
    (metadata.dev(), metadata.ino())
}
fn journal() -> Journal {
    Journal::new([1; 32], [2; 32])
}
fn allocate(journal: &mut Journal, device: u8) -> Intent {
    journal
        .allocate([device; 32], hex::encode([7; 16]), 4, 1280)
        .unwrap()
}
#[test]
fn interrupted_caller_publication_reopens_same_operation_without_activation_or_replacement() {
    for fault in [Fault::BeforeRename, Fault::AfterRename] {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("unrelated"), b"keep").unwrap();
        let expected = identity(root.path());
        let mut store = Store::create(root.path(), [1; 32], expected).unwrap();
        let mut next = journal();
        let intent = allocate(&mut next, 3);
        store.fault = Some(fault);
        assert!(store.save_caller([2; 32], None, &next).is_err());
        assert!(store.caller_journal([2; 32]).is_err());
        drop(store);
        let mut reopened = Store::open(root.path(), [1; 32], expected).unwrap();
        if fault == Fault::BeforeRename {
            assert!(reopened.caller_journal([2; 32]).is_err());
        }
        reopened.recover_caller([2; 32]).unwrap();
        let mut saved = reopened.caller_journal([2; 32]).unwrap().unwrap();
        assert_eq!(saved, next);
        assert_eq!(
            saved.records().find(|record| record.device == [3; 32]),
            Some(&intent)
        );
        assert!(
            saved
                .allocate([3; 32], hex::encode([8; 16]), 5, 1280)
                .is_err()
        );
        assert!(!reopened.book().unwrap().enabled());
        assert_eq!(
            std::fs::read(root.path().join("unrelated")).unwrap(),
            b"keep"
        );
        assert!(
            !root
                .path()
                .join(super::super::DIRECTORY)
                .join(NEXT)
                .exists()
        );
    }
}
#[test]
fn terminal_prefix_cannot_skip_an_active_peer_or_reuse_an_unacknowledged_operation() {
    let mut saved = journal();
    let first = allocate(&mut saved, 3);
    let second = allocate(&mut saved, 4);
    saved.mark_terminal(&second).unwrap();
    assert!(saved.retirement_prefix().is_none());
    assert!(
        saved
            .acknowledge_retirement(second.operation.sequence)
            .is_err()
    );
    assert!(
        saved
            .allocate([4; 32], hex::encode([7; 16]), 4, 1280)
            .is_err()
    );
    saved.mark_terminal(&first).unwrap();
    let (namespace, through) = saved.retirement_prefix().unwrap();
    assert_eq!(through, 2);
    saved.acknowledge_retirement(through).unwrap();
    let third = allocate(&mut saved, 4);
    assert_eq!(third.operation.namespace, namespace);
    assert_eq!(third.operation.sequence, 3);
    let mut missing = saved.clone();
    missing.records.clear();
    assert!(missing.validate([1; 32], [2; 32]).is_err());
}
#[test]
fn caller_partial_stage_identity_and_predecessor_mismatches_preserve_evidence() {
    let root = tempfile::tempdir().unwrap();
    let expected = identity(root.path());
    let mut store = Store::create(root.path(), [1; 32], expected).unwrap();
    let mut first = journal();
    allocate(&mut first, 3);
    store.save_caller([2; 32], None, &first).unwrap();
    assert!(store.caller_journal([9; 32]).is_err());
    let before = read(&store.directory, STATE).unwrap().unwrap();
    let stage = root.path().join(super::super::DIRECTORY).join(NEXT);
    std::fs::write(&stage, b"{partial").unwrap();
    std::fs::set_permissions(&stage, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(store.recover_caller([2; 32]).is_err());
    assert_eq!(std::fs::read(&stage).unwrap(), b"{partial");
    assert_eq!(read(&store.directory, STATE).unwrap().unwrap(), before);
    // Replace only this test's malformed staging bytes with a wrong predecessor.
    let wrong = serde_json::to_vec(&Staged {
        previous: Some([9; 32]),
        journal: first,
    })
    .unwrap();
    std::fs::write(&stage, &wrong).unwrap();
    assert!(store.recover_caller([2; 32]).is_err());
    assert_eq!(std::fs::read(&stage).unwrap(), wrong);
    assert_eq!(read(&store.directory, STATE).unwrap().unwrap(), before);
}
