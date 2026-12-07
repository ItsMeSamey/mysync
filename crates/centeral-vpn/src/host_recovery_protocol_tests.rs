//! Pure recovery-receipt regressions. No helper/process/network/route activity.
use super::*;
fn request() -> RecoveryRequest {
    RecoveryRequest {
        request_id: [1; 16],
        open_nonce: [2; 16],
        expected_lease: Some(LeaseId([3; 16])),
    }
}
fn receipt() -> RecoveryReceipt {
    RecoveryReceipt {
        request_id: [1; 16],
        recorded_open_nonce: Some([2; 16]),
        lease_id: LeaseId([3; 16]),
        invoking_uid: 1000,
        original_owner_pid: 42,
        original_owner_start_ticks: 7,
        original_owner_boot_id: "original-boot".into(),
        namespace_device: 1,
        namespace_inode: 2,
        cleanup: KernelRecoveryOutcome {
            original_owner_generation_gone_observed: true,
            owned_firewall_removed: true,
            original_link_and_route_absent: true,
            journal_finalized: true,
        },
        root_journal_closed: true,
    }
}
#[test]
fn exact_target_kernel_receipt_is_valid() {
    assert!(receipt().validates(&request(), 1000));
}
#[test]
fn different_lease_nonce_or_uid_never_clears_debt() {
    let mut r = receipt();
    r.lease_id = LeaseId([4; 16]);
    assert!(!r.validates(&request(), 1000));
    let mut r = receipt();
    r.recorded_open_nonce = Some([5; 16]);
    assert!(!r.validates(&request(), 1000));
    assert!(!receipt().validates(&request(), 1001));
}
#[test]
fn lost_offer_requires_persisted_nonce() {
    let mut q = request();
    q.expected_lease = None;
    assert!(receipt().validates(&q, 1000));
    let mut r = receipt();
    r.recorded_open_nonce = None;
    assert!(!r.validates(&q, 1000));
}
#[test]
fn historical_journal_requires_exact_saved_offer() {
    let mut r = receipt();
    r.recorded_open_nonce = None;
    assert!(r.validates(&request(), 1000));
    let mut q = request();
    q.expected_lease = Some(LeaseId([9; 16]));
    assert!(!r.validates(&q, 1000));
}
#[test]
fn pid_absence_alone_is_not_kernel_cleanup() {
    let mut r = receipt();
    r.cleanup.owned_firewall_removed = false;
    assert!(!r.validates(&request(), 1000));
    let mut r = receipt();
    r.cleanup.original_link_and_route_absent = false;
    assert!(!r.validates(&request(), 1000));
    let mut r = receipt();
    r.cleanup.journal_finalized = false;
    assert!(!r.validates(&request(), 1000));
}
#[test]
fn recovery_receipt_never_claims_old_worker_join() {
    let value = serde_json::to_value(receipt()).unwrap();
    assert!(value.get("old_child_wait").is_none());
    assert!(value["cleanup"].get("packet_workers_joined").is_none());
}
