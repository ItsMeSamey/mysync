use super::super::{DIRECTORY, Fault, Journal};
use super::*;
use std::os::unix::fs::MetadataExt;
fn root() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}
fn identity(path: &std::path::Path) -> (u64, u64) {
    let stat = std::fs::metadata(path).unwrap();
    (stat.dev(), stat.ino())
}
fn setup() -> (tempfile::TempDir, Store) {
    let root = root();
    let mut store = Store::create(root.path(), [1; 32], identity(root.path())).unwrap();
    store
        .save_caller([2; 32], None, &Journal::new([1; 32], [2; 32]))
        .unwrap();
    (root, store)
}
fn originals(root: &std::path::Path) -> [Vec<u8>; 2] {
    let dir = root.join(DIRECTORY);
    [
        std::fs::read(dir.join("checkpoint.json")).unwrap(),
        std::fs::read(dir.join("caller.json")).unwrap(),
    ]
}
fn publication(revision: u64, expiry: u64) -> Publication {
    Publication::advertise(revision, expiry, vec!["192.168.1.0/24".parse().unwrap()], 1).unwrap()
}
#[test]
fn subnet_opt_in_is_separate_and_absence_is_read_only() {
    let (root, mut store) = setup();
    let before = originals(root.path());
    let dir = root.path().join(DIRECTORY);
    assert_eq!(store.subnet_checkpoint([2; 32]).unwrap(), None);
    assert!(!dir.join(STATE).exists() && !dir.join(NEXT).exists());
    let unexplained = Checkpoint::empty([1; 32], [2; 32])
        .with_publication(publication(1, 100))
        .unwrap();
    assert!(store.save_subnet([2; 32], None, &unexplained).is_err());
    assert!(!dir.join(STATE).exists() && !dir.join(NEXT).exists());
    let initial = store.initialize_subnet([2; 32]).unwrap();
    let bytes = std::fs::read(dir.join(STATE)).unwrap();
    assert_eq!(initial.revision(), 1);
    assert_eq!(store.initialize_subnet([2; 32]).unwrap(), initial);
    assert_eq!(std::fs::read(dir.join(STATE)).unwrap(), bytes);
    assert!(store.subnet_checkpoint([9; 32]).is_err());
    let wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    for field in ["selected", "live", "generation"] {
        assert!(wire["checkpoint"].get(field).is_none());
    }
    assert_eq!(originals(root.path()), before);
    assert!(store.book().is_ok());
}
#[test]
fn subnet_write_failures_require_recovery_without_disabling_endpoint_book() {
    for fault in [Fault::BeforeRename, Fault::AfterRename] {
        let (root, mut store) = setup();
        let before = originals(root.path());
        let old = store.initialize_subnet([2; 32]).unwrap();
        let dir = root.path().join(DIRECTORY);
        let old_bytes = std::fs::read(dir.join(STATE)).unwrap();
        let next = old.with_publication(publication(1, 100)).unwrap();
        store.fault = Some(fault);
        assert!(store.save_subnet([2; 32], Some(&old), &next).is_err());
        assert!(store.subnet_checkpoint([2; 32]).is_err());
        assert!(store.save_subnet([2; 32], Some(&old), &next).is_err());
        assert!(store.book().is_ok());
        assert_eq!(originals(root.path()), before);
        if fault == Fault::BeforeRename {
            assert_eq!(std::fs::read(dir.join(STATE)).unwrap(), old_bytes);
            assert!(dir.join(NEXT).exists());
        } else {
            let (_, committed) = store
                .decode_subnet(&std::fs::read(dir.join(STATE)).unwrap(), [2; 32])
                .unwrap();
            assert_eq!(committed, next);
            assert!(!dir.join(NEXT).exists());
        }
        drop(store);
        let mut reopened = Store::open(root.path(), [1; 32], identity(root.path())).unwrap();
        if fault == Fault::BeforeRename {
            assert!(reopened.subnet_checkpoint([2; 32]).is_err());
        }
        reopened.recover_subnet([2; 32]).unwrap();
        assert_eq!(
            reopened.subnet_checkpoint([2; 32]).unwrap(),
            Some(next.clone())
        );
        assert!(!dir.join(NEXT).exists());
        let bytes = std::fs::read(dir.join(STATE)).unwrap();
        reopened.recover_subnet([2; 32]).unwrap();
        assert_eq!(std::fs::read(dir.join(STATE)).unwrap(), bytes);
        assert_eq!(reopened.subnet_checkpoint([2; 32]).unwrap(), Some(next));
        assert_eq!(originals(root.path()), before);
        assert!(reopened.book().is_ok());
    }
}
#[test]
fn malformed_and_wrong_predecessor_subnet_stages_are_retained() {
    let (root, mut store) = setup();
    let before = originals(root.path());
    let old = store.initialize_subnet([2; 32]).unwrap();
    let dir = root.path().join(DIRECTORY);
    let old_bytes = std::fs::read(dir.join(STATE)).unwrap();
    let next = old.with_publication(publication(1, 100)).unwrap();
    store.fault = Some(Fault::BeforeRename);
    assert!(store.save_subnet([2; 32], Some(&old), &next).is_err());
    let staged: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join(NEXT)).unwrap()).unwrap();
    let mut wrong_previous = staged.clone();
    wrong_previous["previous"] = serde_json::to_value([9u8; 32]).unwrap();
    let mut unsupported = staged;
    unsupported["checkpoint"]["version"] = serde_json::json!(2);
    for bad in [
        b"{".to_vec(),
        serde_json::to_vec(&wrong_previous).unwrap(),
        serde_json::to_vec(&unsupported).unwrap(),
    ] {
        // This is an owned temporary fixture; overwrite preserves its 0600 inode.
        std::fs::write(dir.join(NEXT), &bad).unwrap();
        assert!(store.recover_subnet([2; 32]).is_err());
        assert!(store.subnet_checkpoint([2; 32]).is_err());
        assert_eq!(std::fs::read(dir.join(NEXT)).unwrap(), bad);
        assert_eq!(std::fs::read(dir.join(STATE)).unwrap(), old_bytes);
        assert_eq!(originals(root.path()), before);
        assert!(store.book().is_ok());
    }
}

#[test]
fn original_pending_outcome_cannot_be_deleted_rolled_back_or_replaced() {
    for replacement in ["missing", "rollback", "same-bytes-new-inode"] {
        let (root, mut store) = setup();
        let original_files = originals(root.path());
        let old = store.initialize_subnet([2; 32]).unwrap();
        let dir = root.path().join(DIRECTORY);
        let old_bytes = std::fs::read(dir.join(STATE)).unwrap();
        let next = old.with_observation([3; 32], publication(2, 50)).unwrap();
        store.fault = Some(Fault::AfterRename);
        assert!(store.save_subnet([2; 32], Some(&old), &next).is_err());
        let intended = std::fs::read(dir.join(STATE)).unwrap();
        match replacement {
            "missing" => std::fs::remove_file(dir.join(STATE)).unwrap(),
            "rollback" => std::fs::write(dir.join(STATE), &old_bytes).unwrap(),
            _ => {
                use std::io::Write;
                use std::os::unix::fs::OpenOptionsExt;
                // Keep the original inode linked under a different fixture
                // name, so the replacement cannot recycle its identity.
                std::fs::rename(dir.join(STATE), dir.join("owned-original-outcome")).unwrap();
                let mut replacement = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(dir.join(STATE))
                    .unwrap();
                replacement.write_all(&intended).unwrap();
            }
        }
        let observed = std::fs::read(dir.join(STATE)).ok();
        assert!(store.recover_subnet([2; 32]).is_err());
        assert!(store.subnet_checkpoint([2; 32]).is_err());
        assert_eq!(std::fs::read(dir.join(STATE)).ok(), observed);
        assert_eq!(originals(root.path()), original_files);
        assert!(store.book().is_ok());
    }
}

#[test]
fn valid_but_different_stage_cannot_replace_original_pending_intent() {
    let (root, mut store) = setup();
    let before = originals(root.path());
    let old = store.initialize_subnet([2; 32]).unwrap();
    let dir = root.path().join(DIRECTORY);
    let old_bytes = std::fs::read(dir.join(STATE)).unwrap();
    let intended = old.with_observation([3; 32], publication(2, 50)).unwrap();
    store.fault = Some(Fault::BeforeRename);
    assert!(store.save_subnet([2; 32], Some(&old), &intended).is_err());
    let exact = std::fs::read(dir.join(NEXT)).unwrap();
    let different = old.with_observation([3; 32], publication(1, 100)).unwrap();
    let substituted = serde_json::to_vec(&Staged {
        previous: Some(Sha256::digest(&old_bytes).into()),
        checkpoint: different.wire().unwrap(),
    })
    .unwrap();
    // The alternative is structurally valid with the same predecessor, but
    // would lose the original higher revision if accepted as recovery.
    assert!(different.follows(&old));
    std::fs::write(dir.join(NEXT), &substituted).unwrap();
    assert!(store.recover_subnet([2; 32]).is_err());
    assert_eq!(std::fs::read(dir.join(NEXT)).unwrap(), substituted);
    assert_eq!(std::fs::read(dir.join(STATE)).unwrap(), old_bytes);
    std::fs::write(dir.join(NEXT), &exact).unwrap();
    store.recover_subnet([2; 32]).unwrap();
    assert_eq!(store.subnet_checkpoint([2; 32]).unwrap(), Some(intended));
    assert_eq!(originals(root.path()), before);
}

#[test]
fn exact_original_outcome_recovers_on_both_sides_of_rename() {
    for fault in [Fault::BeforeRename, Fault::AfterRename] {
        let (root, mut store) = setup();
        let before = originals(root.path());
        let old = store.initialize_subnet([2; 32]).unwrap();
        let next = old.with_observation([3; 32], publication(2, 50)).unwrap();
        store.fault = Some(fault);
        assert!(store.save_subnet([2; 32], Some(&old), &next).is_err());
        assert!(store.subnet_checkpoint([2; 32]).is_err());
        store.recover_subnet([2; 32]).unwrap();
        assert_eq!(store.subnet_checkpoint([2; 32]).unwrap(), Some(next));
        assert_eq!(originals(root.path()), before);
    }
}
#[test]
fn expired_newer_high_water_and_withdrawal_survive_reopen_without_fallback() {
    let (root, mut store) = setup();
    let before = originals(root.path());
    let initial = store.initialize_subnet([2; 32]).unwrap();
    let first_publication = publication(1, 100);
    let first = initial
        .with_observation([3; 32], first_publication.clone())
        .unwrap();
    store.save_subnet([2; 32], Some(&initial), &first).unwrap();
    let expired_publication = publication(2, 50);
    let newer = first
        .with_observation([3; 32], expired_publication.clone())
        .unwrap();
    store.save_subnet([2; 32], Some(&first), &newer).unwrap();
    assert!(first_publication.eligible_at(60).is_ok());
    assert!(expired_publication.eligible_at(60).is_err());
    assert!(newer.with_observation([3; 32], first_publication).is_err());
    let conflict =
        Publication::advertise(2, 50, vec!["192.168.2.0/24".parse().unwrap()], 1).unwrap();
    assert!(newer.with_observation([3; 32], conflict).is_err());
    assert_eq!(
        newer
            .with_observation([3; 32], expired_publication)
            .unwrap(),
        newer
    );
    let dir = root.path().join(DIRECTORY);
    let bytes = std::fs::read(dir.join(STATE)).unwrap();
    store.save_subnet([2; 32], Some(&newer), &newer).unwrap();
    assert_eq!(std::fs::read(dir.join(STATE)).unwrap(), bytes);
    let mut dropped = newer.clone();
    dropped.observations.clear();
    dropped.revision += 1;
    assert!(store.save_subnet([2; 32], Some(&newer), &dropped).is_err());
    assert_eq!(std::fs::read(dir.join(STATE)).unwrap(), bytes);
    drop(store);
    let mut reopened = Store::open(root.path(), [1; 32], identity(root.path())).unwrap();
    let current = reopened.subnet_checkpoint([2; 32]).unwrap().unwrap();
    assert_eq!(current, newer);
    assert_eq!(current.policy(), initial.policy());
    let (_, observed) = current.observations().next().unwrap();
    assert_eq!(observed.revision(), 2);
    assert!(observed.eligible_at(60).is_err());
    let withdrawn = current
        .with_observation([3; 32], Publication::withdraw(3).unwrap())
        .unwrap();
    reopened
        .save_subnet([2; 32], Some(&current), &withdrawn)
        .unwrap();
    assert!(
        withdrawn
            .with_observation([3; 32], publication(2, 100))
            .is_err()
    );
    drop(reopened);
    let reopened = Store::open(root.path(), [1; 32], identity(root.path())).unwrap();
    let current = reopened.subnet_checkpoint([2; 32]).unwrap().unwrap();
    assert_eq!(current, withdrawn);
    let (_, observed) = current.observations().next().unwrap();
    assert!(observed.withdrawn() && observed.eligible_at(u64::MAX).is_err());
    assert_eq!(originals(root.path()), before);
    assert!(reopened.book().is_ok());
}
#[test]
fn interrupted_initial_subnet_opt_in_recovers_only_empty_desired_state() {
    let (root, mut store) = setup();
    let before = originals(root.path());
    let dir = root.path().join(DIRECTORY);
    store.fault = Some(Fault::BeforeRename);
    assert!(store.initialize_subnet([2; 32]).is_err());
    assert!(!dir.join(STATE).exists() && dir.join(NEXT).exists());
    assert!(store.subnet_checkpoint([2; 32]).is_err());
    assert!(store.book().is_ok());
    assert_eq!(originals(root.path()), before);
    drop(store);
    let mut reopened = Store::open(root.path(), [1; 32], identity(root.path())).unwrap();
    assert!(reopened.subnet_checkpoint([2; 32]).is_err());
    reopened.recover_subnet([2; 32]).unwrap();
    let recovered = reopened.subnet_checkpoint([2; 32]).unwrap().unwrap();
    assert!(recovered.initial());
    assert!(recovered.publication().is_none());
    assert_eq!(recovered.observations().count(), 0);
    assert_eq!(recovered.policy().grants().count(), 0);
    assert!(!dir.join(NEXT).exists());
    assert_eq!(originals(root.path()), before);
}
