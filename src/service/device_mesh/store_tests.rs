use super::{
    addressing::AddressBook,
    store::{DIRECTORY, Fault, Store},
};
use std::os::unix::fs::{MetadataExt, PermissionsExt};

fn root() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}
fn identity(path: &std::path::Path) -> (u64, u64) {
    let stat = std::fs::metadata(path).unwrap();
    (stat.dev(), stat.ino())
}

#[test]
fn explicit_creation_restart_lock_and_preserved_unrelated_data() {
    let root = root();
    std::fs::write(root.path().join("existing-profile"), b"preserve").unwrap();
    assert!(Store::open(root.path(), [1; 32], identity(root.path())).is_err());
    assert!(!root.path().join(DIRECTORY).exists());
    let mut store = Store::create(root.path(), [1; 32], identity(root.path())).unwrap();
    assert!(!store.book().unwrap().enabled());
    assert!(Store::open(root.path(), [1; 32], identity(root.path())).is_err());
    let next = store.book().unwrap().with_device([2; 32]).unwrap();
    store.commit(&next).unwrap();
    let enabled = next.with_enabled(true).unwrap();
    store.commit(&enabled).unwrap();
    drop(store);
    let reopened = Store::open(root.path(), [1; 32], identity(root.path())).unwrap();
    assert_eq!(reopened.book().unwrap(), &enabled);
    assert_eq!(
        std::fs::read(root.path().join("existing-profile")).unwrap(),
        b"preserve"
    );
    drop(reopened);
    assert!(Store::open(root.path(), [9; 32], identity(root.path())).is_err());
    assert!(Store::create(root.path(), [1; 32], identity(root.path())).is_err());
}

#[test]
fn staged_write_failure_and_post_rename_failure_require_real_durability_recovery() {
    for fault in [Fault::BeforeRename, Fault::AfterRename] {
        let root = root();
        let mut store = Store::create(root.path(), [1; 32], identity(root.path())).unwrap();
        let old = store.book().unwrap().clone();
        let next = old.with_device([2; 32]).unwrap();
        store.fault = Some(fault);
        assert!(store.commit(&next).is_err());
        assert!(store.book().is_err());
        assert!(store.commit(&old.with_device([3; 32]).unwrap()).is_err());
        drop(store);
        let mut reopened = Store::open(root.path(), [1; 32], identity(root.path())).unwrap();
        if fault == Fault::BeforeRename {
            assert!(reopened.book().is_err());
        }
        reopened.recover_checkpoint().unwrap();
        assert_eq!(reopened.book().unwrap(), &next);
        assert!(!root.path().join(DIRECTORY).join("checkpoint.next").exists());
    }
}

#[test]
fn retired_handle_cannot_block_reopen_or_write_after_unlock() {
    let root = root();
    let mut old = Store::create(root.path(), [1; 32], identity(root.path())).unwrap();
    let baseline = old.book().unwrap().clone();
    old.release().unwrap();
    old.release().unwrap();
    let mut current = Store::open(root.path(), [1; 32], identity(root.path())).unwrap();
    assert!(old.book().is_err());
    assert!(old.commit(&baseline.with_device([2; 32]).unwrap()).is_err());
    assert!(old.recover_checkpoint().is_err());
    let next = baseline.with_device([3; 32]).unwrap();
    current.commit(&next).unwrap();
    drop(old);
    assert!(Store::open(root.path(), [1; 32], identity(root.path())).is_err());
    assert_eq!(current.book().unwrap(), &next);
}

#[test]
fn malformed_staging_and_incomplete_initialization_remain_untouched() {
    let root = root();
    let store = Store::create(root.path(), [1; 32], identity(root.path())).unwrap();
    drop(store);
    let next = root.path().join(DIRECTORY).join("checkpoint.next");
    std::fs::write(&next, b"{partial").unwrap();
    std::fs::set_permissions(&next, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(Store::open(root.path(), [1; 32], identity(root.path())).is_err());
    assert_eq!(std::fs::read(&next).unwrap(), b"{partial");
    let other = self::root();
    std::fs::create_dir(other.path().join(DIRECTORY)).unwrap();
    assert!(Store::create(other.path(), [1; 32], identity(other.path())).is_err());
    assert!(Store::open(other.path(), [1; 32], identity(other.path())).is_err());
    assert_eq!(
        std::fs::read_dir(other.path().join(DIRECTORY))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn account_path_replacement_never_writes_replacement_or_adopts_new_identity() {
    let base = root();
    let account = base.path().join("account");
    std::fs::create_dir(&account).unwrap();
    let expected = identity(&account);
    let mut store = Store::create(&account, [1; 32], expected).unwrap();
    let next = store.book().unwrap().with_device([2; 32]).unwrap();
    let moved = base.path().join("original-account");
    std::fs::rename(&account, &moved).unwrap();
    std::fs::create_dir(&account).unwrap();
    std::fs::write(account.join("unrelated"), b"other owner").unwrap();
    assert!(store.commit(&next).is_err());
    assert!(Store::create(&account, [1; 32], expected).is_err());
    assert!(!account.join(DIRECTORY).exists());
    assert_eq!(
        std::fs::read(account.join("unrelated")).unwrap(),
        b"other owner"
    );
    drop(store);
    let reopened = Store::open(&moved, [1; 32], expected).unwrap();
    assert_eq!(reopened.book().unwrap(), &AddressBook::create([1; 32]));
}

#[test]
fn revoked_checkpoint_survives_restart_and_cannot_be_overwritten_by_stale_successor() {
    let root = root();
    let mut store = Store::create(root.path(), [1; 32], identity(root.path())).unwrap();
    let old = store.book().unwrap().with_device([2; 32]).unwrap();
    store.commit(&old).unwrap();
    let revoked = old.with_revoked([2; 32]).unwrap();
    store.commit(&revoked).unwrap();
    assert!(store.commit(&old.with_enabled(true).unwrap()).is_err());
    drop(store);
    let reopened = Store::open(root.path(), [1; 32], identity(root.path())).unwrap();
    assert!(reopened.book().unwrap().with_device([2; 32]).is_err());
    assert_eq!(reopened.book().unwrap(), &revoked);
}
