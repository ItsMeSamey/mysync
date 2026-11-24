use super::*;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::sync::atomic::{AtomicU64, Ordering};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    path: PathBuf,
    fd: OwnedFd,
}
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "centeral-recovery-publication-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        let fd = open_directory(&path, rustix::process::getuid().as_raw()).unwrap();
        Self { path, fd }
    }
    fn write(&self, name: &str, bytes: &[u8]) {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(self.path.join(name))
            .unwrap();
        file.write_all(bytes).unwrap();
        file.sync_all().unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
fn intent() -> RecoveryIntent {
    RecoveryIntent {
        version: 1,
        approval_digest: [8; 32],
        owner_account: "a".repeat(64),
        session_id: "original-session".into(),
        provider_identity: None,
        request: RecoveryRequest {
            request_id: [1; 16],
            open_nonce: [2; 16],
            expected_lease: None,
        },
    }
}
#[test]
fn complete_staged_intent_keeps_original_correlation_before_publish() {
    let f = Fixture::new();
    let original = intent();
    f.write(
        ".host-recovery-intent.json.next",
        &serde_json::to_vec(&original).unwrap(),
    );
    let saved = staged_intent(&f.fd, rustix::process::getuid().as_raw())
        .unwrap()
        .unwrap();
    assert_eq!(saved.request, original.request);
    durable(&f.fd, "host-recovery-intent.json", &saved).unwrap();
    assert!(!f.path.join(".host-recovery-intent.json.next").exists());
    let final_value: RecoveryIntent =
        serde_json::from_slice(&std::fs::read(f.path.join("host-recovery-intent.json")).unwrap())
            .unwrap();
    assert_eq!(final_value.request, original.request);
}
#[test]
fn partial_never_published_intent_is_preserved_without_permanent_retry_debt() {
    let f = Fixture::new();
    f.write(".host-recovery-intent.json.next", b"{partial");
    assert!(
        staged_intent(&f.fd, rustix::process::getuid().as_raw())
            .unwrap()
            .is_none()
    );
    let failed = std::fs::read_dir(&f.path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(".host-recovery-intent.failed-")
        })
        .unwrap();
    assert_eq!(std::fs::read(failed).unwrap(), b"{partial");
    durable(&f.fd, "host-recovery-intent.json", &intent()).unwrap();
}
#[test]
fn a_published_different_intent_is_never_overwritten() {
    let f = Fixture::new();
    let original = intent();
    durable(&f.fd, "host-recovery-intent.json", &original).unwrap();
    let before = std::fs::read(f.path.join("host-recovery-intent.json")).unwrap();
    let mut changed = intent();
    changed.request.request_id = [9; 16];
    assert!(durable(&f.fd, "host-recovery-intent.json", &changed).is_err());
    assert_eq!(
        std::fs::read(f.path.join("host-recovery-intent.json")).unwrap(),
        before
    );
}
#[test]
fn foreign_linked_temp_is_neither_followed_nor_quarantined() {
    let f = Fixture::new();
    f.write("foreign", b"{partial");
    std::os::unix::fs::symlink(
        f.path.join("foreign"),
        f.path.join(".host-recovery-intent.json.next"),
    )
    .unwrap();
    assert!(staged_intent(&f.fd, rustix::process::getuid().as_raw()).is_err());
    assert_eq!(std::fs::read(f.path.join("foreign")).unwrap(), b"{partial");
}
