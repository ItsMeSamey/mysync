use super::*;

fn active<G>() -> Ledger<G> {
    let mut ledger = Ledger::default();
    ledger.activate().unwrap();
    ledger
}

fn guard(gate: &Arc<Gate>) -> Count {
    gate.enter().unwrap();
    Count(gate.clone())
}
#[test]
fn pending_write_retains_count_and_replays_same_identity() {
    let gate = Arc::new(Gate::new());
    let mut ledger = active();
    let write = ledger.insert(vec![1, 2, 3], guard(&gate)).unwrap();
    assert_eq!(gate.count(), 1);
    assert_eq!(ledger.pending.as_ref().unwrap().write, write);
    assert!(ledger.insert(vec![4], guard(&gate)).is_err());
    assert_eq!(gate.count(), 1);
    ledger
        .settle(write.id, DeviceSubnetWriteOutcome::Written)
        .unwrap();
    assert_eq!(gate.count(), 0);
    assert_eq!(ledger.written, 1);
}
#[test]
fn lost_settlement_reply_is_idempotent_without_second_credit() {
    let gate = Arc::new(Gate::new());
    let mut ledger = active();
    let first = ledger.insert(vec![1], guard(&gate)).unwrap();
    ledger
        .settle(first.id, DeviceSubnetWriteOutcome::Written)
        .unwrap();
    ledger
        .settle(first.id, DeviceSubnetWriteOutcome::Written)
        .unwrap();
    assert!(
        ledger
            .settle(first.id, DeviceSubnetWriteOutcome::NotAttempted)
            .is_err()
    );
    let second = ledger.insert(vec![2], guard(&gate)).unwrap();
    ledger
        .settle(first.id, DeviceSubnetWriteOutcome::Written)
        .unwrap();
    assert_eq!(ledger.pending.as_ref().unwrap().write.id, second.id);
    assert_eq!(gate.count(), 1);
    assert_eq!(ledger.written, 1);
    ledger
        .settle(second.id, DeviceSubnetWriteOutcome::NotAttempted)
        .unwrap();
    assert_eq!(gate.count(), 0);
    assert_eq!(ledger.not_attempted, 1);
}
#[test]
fn wrong_or_future_receipt_does_not_release_original_packet() {
    let gate = Arc::new(Gate::new());
    let mut ledger = active();
    let write = ledger.insert(vec![1], guard(&gate)).unwrap();
    for id in [0, write.id + 1, u64::MAX] {
        assert!(
            ledger
                .settle(id, DeviceSubnetWriteOutcome::Written)
                .is_err()
        );
        assert_eq!(gate.count(), 1);
    }
    ledger.joined().unwrap();
    assert_eq!(gate.count(), 0);
    assert_eq!(ledger.unknown, 1);
}
#[tokio::test]
async fn admission_close_does_not_invent_write_completion() {
    let gate = Arc::new(Gate::new());
    let mut ledger = active();
    let write = ledger.insert(vec![1], guard(&gate)).unwrap();
    gate.close();
    assert!(
        tokio::time::timeout(Duration::from_millis(10), gate.drained())
            .await
            .is_err()
    );
    assert_eq!(ledger.written, 0);
    ledger
        .settle(write.id, DeviceSubnetWriteOutcome::NotAttempted)
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), gate.drained())
        .await
        .unwrap();
    assert_eq!(ledger.not_attempted, 1);
    assert_eq!(ledger.unknown, 0);
}
#[test]
fn actual_join_records_unknown_once_and_rejects_late_success() {
    let gate = Arc::new(Gate::new());
    let mut ledger = active();
    let write = ledger.insert(vec![1], guard(&gate)).unwrap();
    gate.close();
    ledger.joined().unwrap();
    ledger.joined().unwrap();
    assert_eq!((ledger.unknown, ledger.written, gate.count()), (1, 0, 0));
    assert!(
        ledger
            .settle(write.id, DeviceSubnetWriteOutcome::Written)
            .is_err()
    );
    let other = Arc::new(Gate::new());
    assert!(ledger.insert(vec![2], guard(&other)).is_err());
    assert_eq!(other.count(), 0);
}
#[test]
fn exhausted_write_identity_cannot_wrap_or_lose_a_pending_guard() {
    let gate = Arc::new(Gate::new());
    let mut ledger = Ledger {
        sequence: i64::MAX as u64,
        ..active()
    };
    assert!(ledger.insert(vec![1], guard(&gate)).is_err());
    assert_eq!(gate.count(), 0);
    assert!(ledger.pending.is_none());
}
#[tokio::test]
async fn abandoned_preparation_does_not_claim_writer_join_or_delivery() {
    let writer = Writer::new();
    assert!(
        tokio::time::timeout(Duration::from_millis(10), writer.wait_settled())
            .await
            .is_err()
    );
    writer.abandon_prepared();
    tokio::time::timeout(Duration::from_secs(1), writer.wait_settled())
        .await
        .unwrap()
        .unwrap();
    let mut ledger = writer.ledger.lock().unwrap();
    assert_eq!(ledger.phase, Phase::Abandoned);
    assert_eq!((ledger.written, ledger.unknown), (0, 0));
    assert!(ledger.activate().is_err());
    assert!(ledger.joined().is_err());
}
#[tokio::test]
async fn active_ownership_cannot_be_abandoned_without_original_join() {
    let writer = Writer::new();
    writer.ledger.lock().unwrap().activate().unwrap();
    writer.abandon_prepared();
    assert!(
        tokio::time::timeout(Duration::from_millis(10), writer.wait_settled())
            .await
            .is_err()
    );
    writer.ledger.lock().unwrap().joined().unwrap();
    writer.changed.notify_waiters();
    tokio::time::timeout(Duration::from_secs(1), writer.wait_settled())
        .await
        .unwrap()
        .unwrap();
}
#[tokio::test]
async fn poisoned_ledger_returns_error_instead_of_waiting_forever() {
    let writer = Writer::new();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = writer.ledger.lock().unwrap();
        panic!("owned test poison");
    }));
    assert!(!writer.settled());
    assert!(
        tokio::time::timeout(Duration::from_secs(1), writer.wait_settled())
            .await
            .unwrap()
            .is_err()
    );
}
#[test]
fn preparation_cannot_accept_counted_io_before_activation() {
    let gate = Arc::new(Gate::new());
    let mut ledger = Ledger::default();
    assert!(ledger.insert(vec![1], guard(&gate)).is_err());
    assert_eq!(gate.count(), 0);
    ledger.activate().unwrap();
    assert!(ledger.activate().is_err());
    ledger.insert(vec![1], guard(&gate)).unwrap();
    ledger.abandon_prepared();
    assert_eq!(gate.count(), 1);
    ledger.joined().unwrap();
    assert_eq!(gate.count(), 0);
}
#[test]
fn confirmed_settlement_stays_idempotent_after_join() {
    let gate = Arc::new(Gate::new());
    let mut ledger = active();
    let write = ledger.insert(vec![1], guard(&gate)).unwrap();
    ledger
        .settle(write.id, DeviceSubnetWriteOutcome::Written)
        .unwrap();
    ledger.joined().unwrap();
    ledger
        .settle(write.id, DeviceSubnetWriteOutcome::Written)
        .unwrap();
    assert_eq!((ledger.written, ledger.unknown, gate.count()), (1, 0, 0));
}
