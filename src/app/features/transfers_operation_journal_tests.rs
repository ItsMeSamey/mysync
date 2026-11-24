use super::*;
use centeral_sdk::protocol::SessionStatus;

struct OwnedRoot(PathBuf);

impl OwnedRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "centeral-operation-journal-{}-{}",
            std::process::id(),
            hex::encode(rand::random::<[u8; 16]>())
        ));
        std::fs::create_dir(&path).expect("create exclusive test root");
        Self(path)
    }
    fn directory(&self) -> PathBuf {
        self.0.join("operations")
    }
}
impl Drop for OwnedRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn scope(marker: char) -> Scope {
    Scope {
        account_id: "a".repeat(64),
        device_id: "b".repeat(64),
        endpoint_marker: marker.to_string().repeat(64),
    }
}
fn request(seed: u64) -> (String, Target, BTreeMap<String, String>) {
    let offer = TransferOffer {
        id: format!("{seed:032x}"),
        file_name: format!("owned-{seed}.txt"),
        size: 4,
        sha256: "c".repeat(64),
    };
    (
        offer.id.clone(),
        Target::AccountDevice {
            public_key: "d".repeat(64),
            device_id: "e".repeat(64),
        },
        offer.metadata().expect("valid metadata"),
    )
}
async fn begin(journal: &Journal, seed: u64) -> Intent {
    let (id, target, metadata) = request(seed);
    journal
        .begin(id, target, metadata, scope('1'))
        .await
        .expect("durable admission")
}
fn record(intent: &Intent) -> SessionRecord {
    SessionRecord {
        id: format!("session-{}", intent.transfer_id),
        owner_app: APP_ID.into(),
        target: intent.target.clone(),
        protocol: PROTOCOL.into(),
        transport: SessionTransport::ReliableStream,
        status: SessionStatus::Requested,
        metadata: intent.metadata.clone(),
        created_at: 42,
    }
}
async fn retire(journal: &Journal, intent: &Intent) {
    journal.mark_closing(&intent.handle).await.unwrap();
    journal
        .mark_retire_intent(&intent.handle, scope('1'))
        .await
        .unwrap();
    journal
        .finish_retired(
            &intent.handle,
            scope('1'),
            RetirementEvidence::RetireAcknowledged,
        )
        .await
        .unwrap();
}
fn write_fixture(path: &Path, book: &Book) {
    let mut file = File::create(path).unwrap();
    file.write_all(&serde_json::to_vec(book).unwrap()).unwrap();
    file.sync_all().unwrap();
}

#[tokio::test]
async fn desktop_send_history_reopens_and_retires_the_original_operation() {
    use super::super::{open_history, prepare, restore_records, save};

    let directory = tempfile::tempdir().unwrap();
    let history = directory.path().join("file-transfers").join("account");
    let source = directory.path().join("send.txt");
    std::fs::write(&source, b"keep caller data").unwrap();
    let (root, owner) = open_history(history.clone()).unwrap();
    let journal = Journal::open(root.clone(), scope('1')).await.unwrap();
    let record = prepare(
        source.clone(),
        Target::Device {
            device_id: "c".repeat(64),
        },
        &std::sync::atomic::AtomicBool::new(false),
    )
    .unwrap();
    save(&root, &record).unwrap();
    let intent = journal
        .begin(
            record.offer.id.clone(),
            record.target.clone(),
            record.offer.metadata().unwrap(),
            scope('1'),
        )
        .await
        .unwrap();
    drop(journal);
    drop(owner);

    let (root, owner) = open_history(history).unwrap();
    let saved = root.join(format!("{}.json", record.offer.id));
    let pending = root.join(format!("{}.pending", record.offer.id));
    std::fs::copy(&saved, &pending).unwrap();
    assert!(
        restore_records(&root)
            .unwrap()
            .contains_key(&record.offer.id)
    );
    assert!(!pending.exists());
    let state = root.join("operations").join("state.json");
    let next = state.with_file_name("state.next");
    std::fs::copy(&state, &next).unwrap();
    let journal = Journal::recover(root.clone(), scope('1').account_id)
        .await
        .unwrap()
        .unwrap();
    assert!(!next.exists());
    assert_eq!(journal.pending().await.unwrap(), vec![intent.clone()]);
    retire(&journal, &intent).await;
    drop(journal);
    let journal = Journal::recover(root, scope('1').account_id)
        .await
        .unwrap()
        .unwrap();
    assert!(!journal.has_pending().await.unwrap());
    assert_eq!(
        journal.receipts().await.unwrap()[0].intent.handle,
        intent.handle
    );
    assert_eq!(std::fs::read(&source).unwrap(), b"keep caller data");
    drop((owner, journal));
    directory.close().unwrap();
}

#[tokio::test]
async fn recovery_absence_does_not_allocate_namespaces_or_create_directory() {
    let root = OwnedRoot::new();
    assert!(
        Journal::recover(root.0.clone(), scope('1').account_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(!root.directory().exists());
}

#[tokio::test]
async fn four_lanes_survive_restart_and_retire_only_their_own_prefix() {
    let root = OwnedRoot::new();
    let journal = Journal::open(root.0.clone(), scope('1')).await.unwrap();
    let mut intents = Vec::new();
    for seed in 1..=4 {
        intents.push(begin(&journal, seed).await);
    }
    let (id, target, metadata) = request(5);
    assert!(
        journal
            .begin(id.clone(), target.clone(), metadata.clone(), scope('1'))
            .await
            .is_err()
    );
    let namespaces = intents
        .iter()
        .map(|intent| intent.handle.operation.namespace.clone())
        .collect::<BTreeSet<_>>();
    assert_eq!(namespaces.len(), 4);
    drop(journal);
    let restored = Journal::recover(root.0.clone(), scope('1').account_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored.pending().await.unwrap(), intents);
    retire(&restored, &intents[0]).await;
    let next = restored
        .begin(id, target, metadata, scope('1'))
        .await
        .unwrap();
    assert_eq!(next.handle.lane, intents[0].handle.lane);
    assert_eq!(
        next.handle.operation.namespace,
        intents[0].handle.operation.namespace
    );
    assert_eq!(next.handle.operation.sequence, 2);
    for intent in intents.iter().skip(1) {
        assert_eq!(
            restored
                .pending_for_transfer(&intent.transfer_id)
                .await
                .unwrap()
                .as_ref(),
            Some(intent)
        );
    }
    assert_eq!(
        restored.receipts().await.unwrap()[0].intent.handle,
        intents[0].handle
    );
}

#[tokio::test]
async fn duplicate_transfer_and_wrong_device_cannot_allocate_or_mutate_history() {
    let root = OwnedRoot::new();
    let journal = Journal::open(root.0.clone(), scope('1')).await.unwrap();
    let intent = begin(&journal, 1).await;
    let before = std::fs::read(root.directory().join("state.json")).unwrap();
    let (id, target, metadata) = request(1);
    assert!(
        journal
            .begin(id, target, metadata, scope('1'))
            .await
            .is_err()
    );
    let (id, target, metadata) = request(2);
    let mut wrong = scope('1');
    wrong.device_id = "f".repeat(64);
    assert!(journal.begin(id, target, metadata, wrong).await.is_err());
    assert_eq!(
        std::fs::read(root.directory().join("state.json")).unwrap(),
        before
    );
    assert_eq!(journal.pending().await.unwrap(), vec![intent]);
}

#[tokio::test]
async fn replacement_generation_needs_positive_receipt_before_any_retirement_dispatch() {
    let root = OwnedRoot::new();
    let journal = Journal::open(root.0.clone(), scope('1')).await.unwrap();
    let intent = begin(&journal, 1).await;
    journal.mark_closing(&intent.handle).await.unwrap();
    assert!(
        journal
            .mark_retire_intent(&intent.handle, scope('2'))
            .await
            .is_err()
    );
    assert!(
        journal
            .mark_verified(&intent.handle, scope('2'))
            .await
            .is_err()
    );
    journal
        .observe(&intent.handle, record(&intent))
        .await
        .unwrap();
    journal
        .mark_verified(&intent.handle, scope('2'))
        .await
        .unwrap();
    journal
        .mark_retire_intent(&intent.handle, scope('2'))
        .await
        .unwrap();
    journal
        .finish_retired(
            &intent.handle,
            scope('2'),
            RetirementEvidence::RetireAcknowledged,
        )
        .await
        .unwrap();
    assert!(!journal.has_pending().await.unwrap());
}

#[tokio::test]
async fn observed_retired_barrier_requires_durable_older_retirement_intent() {
    let root = OwnedRoot::new();
    let journal = Journal::open(root.0.clone(), scope('1')).await.unwrap();
    let intent = begin(&journal, 1).await;
    journal.mark_closing(&intent.handle).await.unwrap();
    assert!(
        journal
            .finish_retired(
                &intent.handle,
                scope('2'),
                RetirementEvidence::RetiredBarrierObserved
            )
            .await
            .is_err()
    );
    assert!(
        journal
            .mark_retire_intent(&intent.handle, scope('2'))
            .await
            .is_err()
    );
    journal
        .mark_retire_intent(&intent.handle, scope('1'))
        .await
        .unwrap();
    drop(journal);
    let restored = Journal::recover(root.0.clone(), scope('1').account_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        restored
            .finish_retired(
                &intent.handle,
                scope('2'),
                RetirementEvidence::RetireAcknowledged
            )
            .await
            .is_err()
    );
    restored
        .finish_retired(
            &intent.handle,
            scope('2'),
            RetirementEvidence::RetiredBarrierObserved,
        )
        .await
        .unwrap();
    let receipt = restored.receipts().await.unwrap().remove(0);
    assert_eq!(receipt.intent.retire_intent, Some(scope('1')));
    assert_eq!(receipt.proof_scope, scope('2'));
    assert_eq!(receipt.evidence, RetirementEvidence::RetiredBarrierObserved);
}

#[tokio::test]
async fn failed_observation_fsync_keeps_owned_session_available_only_for_cleanup() {
    let root = OwnedRoot::new();
    let journal = Journal::open(root.0.clone(), scope('1')).await.unwrap();
    let intent = begin(&journal, 1).await;
    let temporary = root.directory().join("state.next");
    std::fs::write(&temporary, b"incomplete write").unwrap();
    let observed = record(&intent);
    assert!(
        journal
            .observe(&intent.handle, observed.clone())
            .await
            .is_err()
    );
    assert!(journal.has_pending().await.unwrap());
    assert!(journal.pending().await.is_err());
    assert!(journal.reconcile_write().await.is_err());
    let candidates = journal.cleanup_candidates().await.unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].observed.as_ref(), Some(&observed));
    assert_eq!(std::fs::read(&temporary).unwrap(), b"incomplete write");
    // This test owns its injected failure. Production never discards corrupt state.
    std::fs::remove_file(&temporary).unwrap();
    journal.reconcile_write().await.unwrap();
    assert!(journal.pending().await.unwrap()[0].observed.is_none());
    assert_eq!(
        journal.live_observations(&intent.handle).await.unwrap(),
        vec![observed.clone()]
    );
    journal
        .observe(&intent.handle, observed.clone())
        .await
        .unwrap();
    assert_eq!(
        journal.pending().await.unwrap()[0].observed.as_ref(),
        Some(&observed)
    );
}

#[tokio::test]
async fn observation_status_can_change_but_immutable_receipt_cannot_be_replaced() {
    let root = OwnedRoot::new();
    let journal = Journal::open(root.0.clone(), scope('1')).await.unwrap();
    let intent = begin(&journal, 1).await;
    let mut observed = record(&intent);
    journal
        .observe(&intent.handle, observed.clone())
        .await
        .unwrap();
    observed.status = SessionStatus::Open;
    journal
        .observe(&intent.handle, observed.clone())
        .await
        .unwrap();
    assert_eq!(
        journal
            .live_observations(&intent.handle)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(journal.cleanup_candidates().await.unwrap().len(), 1);
    let mut changed = observed.clone();
    changed.created_at += 1;
    assert!(
        journal
            .observe(&intent.handle, changed.clone())
            .await
            .is_err()
    );
    assert_eq!(
        journal.pending().await.unwrap()[0].observed.as_ref(),
        Some(&observed)
    );
    assert_eq!(
        journal.live_observations(&intent.handle).await.unwrap(),
        vec![observed.clone(), changed]
    );
    assert!(journal.cleanup_candidates().await.is_err());
    assert!(journal.has_pending().await.unwrap());
}

#[tokio::test]
async fn valid_interrupted_successor_is_synced_and_promoted_before_recovery_returns() {
    let root = OwnedRoot::new();
    let journal = Journal::open(root.0.clone(), scope('1')).await.unwrap();
    let intent = begin(&journal, 1).await;
    let mut successor = read_book(&root.directory().join("state.json")).unwrap();
    successor.intent_mut(&intent.handle).unwrap().closing = true;
    write_fixture(&root.directory().join("state.next"), &successor);
    drop(journal);
    let restored = Journal::recover(root.0.clone(), scope('1').account_id)
        .await
        .unwrap()
        .unwrap();
    assert!(restored.pending().await.unwrap()[0].closing);
    assert!(!root.directory().join("state.next").exists());
    assert_eq!(
        read_book(&root.directory().join("state.json")).unwrap(),
        successor
    );
}

#[tokio::test]
async fn invalid_or_rollback_temporary_is_preserved_without_replacing_main() {
    let root = OwnedRoot::new();
    let journal = Journal::open(root.0.clone(), scope('1')).await.unwrap();
    let pristine = read_book(&root.directory().join("state.json")).unwrap();
    begin(&journal, 1).await;
    let main = std::fs::read(root.directory().join("state.json")).unwrap();
    let temporary = root.directory().join("state.next");
    write_fixture(&temporary, &pristine);
    let stale = std::fs::read(&temporary).unwrap();
    assert!(
        Journal::recover(root.0.clone(), scope('1').account_id)
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&temporary).unwrap(), stale);
    assert_eq!(
        std::fs::read(root.directory().join("state.json")).unwrap(),
        main
    );
    std::fs::write(&temporary, b"{broken").unwrap();
    assert!(
        Journal::recover(root.0.clone(), scope('1').account_id)
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&temporary).unwrap(), b"{broken");
    assert_eq!(
        std::fs::read(root.directory().join("state.json")).unwrap(),
        main
    );
}

#[tokio::test]
async fn wrong_device_does_not_promote_even_a_valid_interrupted_write() {
    let root = OwnedRoot::new();
    let journal = Journal::open(root.0.clone(), scope('1')).await.unwrap();
    let intent = begin(&journal, 1).await;
    let main = std::fs::read(root.directory().join("state.json")).unwrap();
    let mut successor = read_book(&root.directory().join("state.json")).unwrap();
    successor.intent_mut(&intent.handle).unwrap().closing = true;
    let temporary = root.directory().join("state.next");
    write_fixture(&temporary, &successor);
    let mut wrong = scope('1');
    wrong.device_id = "f".repeat(64);
    assert!(Journal::open(root.0.clone(), wrong).await.is_err());
    assert!(temporary.exists());
    assert_eq!(
        std::fs::read(root.directory().join("state.json")).unwrap(),
        main
    );
}

#[tokio::test]
async fn missing_existing_state_does_not_reset_operation_namespaces() {
    let root = OwnedRoot::new();
    std::fs::create_dir(root.directory()).unwrap();
    assert!(
        Journal::recover(root.0.clone(), scope('1').account_id)
            .await
            .is_err()
    );
    assert!(Journal::open(root.0.clone(), scope('1')).await.is_err());
    assert_eq!(std::fs::read_dir(root.directory()).unwrap().count(), 0);
}

#[tokio::test]
async fn live_reconciliation_rejects_rollback_before_promoting_a_temporary() {
    let root = OwnedRoot::new();
    let journal = Journal::open(root.0.clone(), scope('1')).await.unwrap();
    let pristine = read_book(&root.directory().join("state.json")).unwrap();
    begin(&journal, 1).await;
    // Simulated lost/rolled-back main plus a valid-looking old temporary must
    // not displace this live owner's already admitted operation.
    write_fixture(&root.directory().join("state.json"), &pristine);
    write_fixture(&root.directory().join("state.next"), &pristine);
    assert!(journal.reconcile_write().await.is_err());
    assert!(root.directory().join("state.next").exists());
    assert_eq!(journal.cleanup_candidates().await.unwrap().len(), 1);
}

#[tokio::test]
async fn terminal_receipt_recovery_clears_only_exact_pending_and_keeps_namespace() {
    let root = OwnedRoot::new();
    let journal = Journal::open(root.0.clone(), scope('1')).await.unwrap();
    let intent = begin(&journal, 1).await;
    journal.mark_closing(&intent.handle).await.unwrap();
    journal
        .mark_retire_intent(&intent.handle, scope('1'))
        .await
        .unwrap();
    let mut next = read_book(&root.directory().join("state.json")).unwrap();
    let lane = &mut next.lanes[intent.handle.lane];
    let pending = lane.pending.take().unwrap();
    lane.retired_through = pending.handle.operation.sequence;
    lane.last_receipt = Some(Receipt {
        intent: pending,
        proof_scope: scope('1'),
        evidence: RetirementEvidence::RetireAcknowledged,
    });
    write_fixture(&root.directory().join("state.next"), &next);
    journal.reconcile_write().await.unwrap();
    assert!(!journal.has_pending().await.unwrap());
    assert_eq!(journal.receipts().await.unwrap().len(), 1);
    let next_intent = begin(&journal, 2).await;
    assert_eq!(
        next_intent.handle.operation.namespace,
        intent.handle.operation.namespace
    );
    assert_eq!(next_intent.handle.operation.sequence, 2);
}

#[tokio::test]
async fn exhausted_sequences_do_not_roll_over_or_allocate_new_namespaces() {
    let root = OwnedRoot::new();
    let journal = Journal::open(root.0.clone(), scope('1')).await.unwrap();
    for seed in 1..=4 {
        begin(&journal, seed).await;
    }
    let mut book = read_book(&root.directory().join("state.json")).unwrap();
    for lane in &mut book.lanes {
        let mut intent = lane.pending.take().unwrap();
        intent.handle.operation.sequence = u64::MAX - 1;
        intent.closing = true;
        intent.retire_intent = Some(scope('1'));
        lane.next_sequence = u64::MAX;
        lane.retired_through = u64::MAX - 1;
        lane.last_receipt = Some(Receipt {
            intent,
            proof_scope: scope('1'),
            evidence: RetirementEvidence::RetireAcknowledged,
        });
    }
    book.validate().unwrap();
    write_fixture(&root.directory().join("state.json"), &book);
    drop(journal);
    let restored = Journal::recover(root.0.clone(), scope('1').account_id)
        .await
        .unwrap()
        .unwrap();
    let before = std::fs::read(root.directory().join("state.json")).unwrap();
    let (id, target, metadata) = request(5);
    assert!(
        restored
            .begin(id, target, metadata, scope('1'))
            .await
            .is_err()
    );
    assert_eq!(
        std::fs::read(root.directory().join("state.json")).unwrap(),
        before
    );
}

#[test]
fn missing_retirement_prefix_and_changed_namespace_are_rejected() {
    let base = Book::new(&scope('1'));
    let mut replacement = base.clone();
    replacement.lanes[0].namespace = "f".repeat(32);
    assert!(validate_successor(&base, &replacement).is_err());
    let mut lost = base.clone();
    lost.lanes[0].next_sequence = 3;
    assert!(lost.validate().is_err());
}
