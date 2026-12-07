use super::*;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::sync::atomic::{AtomicU64, Ordering};
static NEXT: AtomicU64 = AtomicU64::new(1);
struct Fixture {
    root: PathBuf,
    approval: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "centeral-host-inspection-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let approval = root.join("d".repeat(32));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&approval)
            .unwrap();
        Self { root, approval }
    }
    fn approval(&self, account: &str) {
        let value = serde_json::json!({"version":1,"owner_account":account,"session_id":"session-one",
            "peer":{"session_id":"session-one","account_public_key":"b".repeat(64),"device_id":"device-one","initiated_by_local":false},
            "grant":{"grant_id":"d".repeat(32),"account_public_key":"b".repeat(64),"device_id":"device-one",
                "expires_at_unix_seconds":100,"destination_policy":"internet_only"},"helper_access":"internet_only"});
        write(&self.approval.join("helper-approval.json"), &value);
    }
    fn outcome(&self, session: &str) -> PathBuf {
        let value = HelperExitOutcome {
            session_id: session.into(),
            terminal_error: None,
            session_cleanup_confirmed: true,
            helper_started: false,
            network_never_activated: false,
            helper_closed_receipt: None,
            helper_exit_code: None,
            child_wait_observed: false,
            audit_confirmed: true,
            denied_packets: 0,
        };
        let path = self
            .approval
            .join(format!("helper-outcome-{}.json", "e".repeat(32)));
        write(&path, &value);
        path
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
fn write(path: &Path, value: &impl serde::Serialize) {
    let bytes = serde_json::to_vec(value).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    file.write_all(&bytes).unwrap();
    file.sync_all().unwrap();
}
#[test]
fn exact_original_receipt_is_clean_without_starting_a_host() {
    let fixture = Fixture::new();
    fixture.approval(&"a".repeat(64));
    let path = fixture.outcome("session-one");
    let before = std::fs::read(&path).unwrap();
    let result = inspect_host_recovery(&fixture.root, Some(&"a".repeat(64))).unwrap();
    assert!(!result.has_debt());
    assert_eq!(result.clean_approvals, 1);
    assert_eq!(std::fs::read(path).unwrap(), before);
}
#[test]
fn foreign_clean_session_cannot_clear_original_approval() {
    let fixture = Fixture::new();
    fixture.approval(&"a".repeat(64));
    fixture.outcome("another-session");
    let result = inspect_host_recovery(&fixture.root, None).unwrap();
    assert!(result.has_debt());
    assert_eq!(result.clean_approvals, 0);
    assert!(result.debts[0].reason.contains("another session"));
}
#[test]
fn different_expected_account_cannot_adopt_clean_history() {
    let fixture = Fixture::new();
    fixture.approval(&"a".repeat(64));
    fixture.outcome("session-one");
    let result = inspect_host_recovery(&fixture.root, Some(&"c".repeat(64))).unwrap();
    assert!(result.has_debt());
    assert_eq!(result.clean_approvals, 0);
}
#[test]
fn clean_outcome_without_original_approval_remains_debt() {
    let fixture = Fixture::new();
    fixture.outcome("session-one");
    let result = inspect_host_recovery(&fixture.root, None).unwrap();
    assert!(result.has_debt());
    assert!(result.debts[0].session_id.is_none());
}
#[test]
fn linked_foreign_receipt_is_not_followed() {
    let fixture = Fixture::new();
    fixture.approval(&"a".repeat(64));
    let foreign = fixture.root.join("foreign.json");
    write(&foreign, &serde_json::json!({"unchanged":true}));
    let link = fixture
        .approval
        .join(format!("helper-outcome-{}.json", "e".repeat(32)));
    std::os::unix::fs::symlink(&foreign, &link).unwrap();
    let before = std::fs::read(&foreign).unwrap();
    let result = inspect_host_recovery(&fixture.root, None).unwrap();
    assert!(result.has_debt());
    assert_eq!(std::fs::read(foreign).unwrap(), before);
}
#[test]
fn historical_child_wait_without_network_closure_remains_debt() {
    let fixture = Fixture::new();
    fixture.approval(&"a".repeat(64));
    let value = HelperExitOutcome {
        session_id: "session-one".into(),
        terminal_error: Some("prior crash".into()),
        session_cleanup_confirmed: true,
        helper_started: true,
        network_never_activated: false,
        helper_closed_receipt: None,
        helper_exit_code: Some(1),
        child_wait_observed: true,
        audit_confirmed: true,
        denied_packets: 0,
    };
    write(
        &fixture
            .approval
            .join(format!("helper-outcome-{}.json", "e".repeat(32))),
        &value,
    );
    let result = inspect_host_recovery(&fixture.root, None).unwrap();
    assert!(result.has_debt());
    assert_eq!(result.historical_failures, 1);
}
#[test]
fn unparseable_outcome_is_preserved_as_debt() {
    let fixture = Fixture::new();
    fixture.approval(&"a".repeat(64));
    let path = fixture
        .approval
        .join(format!("helper-outcome-{}.json", "e".repeat(32)));
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    file.write_all(b"{partial").unwrap();
    drop(file);
    let result = inspect_host_recovery(&fixture.root, None).unwrap();
    assert!(result.has_debt());
    assert_eq!(std::fs::read(path).unwrap(), b"{partial");
}
