//! Fault-path tests of the actual driver and durable journal. No sockets or Provider process.
use super::*;
use centeral_sdk::file_transfer::TransferOffer;
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

#[derive(Clone, Debug, PartialEq, Eq)]
enum Call {
    Open(SessionOperationId),
    Query(SessionOperationId),
    Close(String),
    Retire(String, u64),
}

#[derive(Clone)]
enum QueryReply {
    Missing,
    Record(SessionRecord),
    Retired,
}

#[derive(Default)]
struct Script {
    account: String,
    device: String,
    calls: Vec<Call>,
    records: BTreeMap<(String, u64), SessionRecord>,
    watermarks: BTreeMap<String, u64>,
    next_session: u64,
    created_sessions: usize,
    lose_next_open: bool,
    lose_next_retire: bool,
    delayed_open: Option<Intent>,
    query_replies: VecDeque<QueryReply>,
    identity_polls: usize,
    stop_on_identity: Option<(usize, Arc<AtomicBool>)>,
}

struct ScriptApi(Mutex<Script>);
impl ScriptApi {
    fn new(scope: &Scope) -> Self {
        Self(Mutex::new(Script {
            account: scope.account_id.clone(),
            device: scope.device_id.clone(),
            ..Script::default()
        }))
    }
    fn edit<T>(&self, edit: impl FnOnce(&mut Script) -> T) -> T {
        edit(&mut self.0.lock().expect("script lock"))
    }
    fn calls(&self) -> Vec<Call> {
        self.edit(|state| state.calls.clone())
    }
    fn clear_calls(&self) {
        self.edit(|state| state.calls.clear());
    }
    fn record(&self, handle: &Handle) -> SessionRecord {
        self.edit(|state| state.records[&key(&handle.operation)].clone())
    }
    fn assert_no_mutations(&self) {
        assert!(
            self.calls()
                .iter()
                .all(|call| matches!(call, Call::Query(_))),
            "unexpected mutation: {:?}",
            self.calls()
        );
    }
}
fn key(operation: &SessionOperationId) -> (String, u64) {
    (operation.namespace.clone(), operation.sequence)
}
fn failure(code: Option<&str>) -> Failure {
    Failure {
        code: code.map(str::to_owned),
        message: code.unwrap_or("scripted reply loss").to_owned(),
    }
}
fn active(record: &SessionRecord) -> bool {
    !matches!(
        record.status,
        SessionStatus::Closed | SessionStatus::Rejected
    )
}
fn create_record(
    state: &mut Script,
    operation: &SessionOperationId,
    target: Target,
    metadata: BTreeMap<String, String>,
) -> SessionRecord {
    state.next_session += 1;
    state.created_sessions += 1;
    let record = SessionRecord {
        id: format!("owned-fixture-session-{}", state.next_session),
        owner_app: APP_ID.into(),
        target,
        protocol: PROTOCOL.into(),
        transport: SessionTransport::ReliableStream,
        status: SessionStatus::Requested,
        metadata,
        created_at: 100 + state.next_session,
    };
    state.records.insert(key(operation), record.clone());
    record
}
impl SessionApi for ScriptApi {
    async fn current_identity(&self) -> Result<(String, String), Failure> {
        Ok(self.edit(|state| {
            state.identity_polls += 1;
            if let Some((poll, stop)) = &state.stop_on_identity
                && *poll == state.identity_polls
            {
                stop.store(true, Ordering::SeqCst);
            }
            (state.account.clone(), state.device.clone())
        }))
    }
    async fn admit(
        &self,
        operation: SessionOperationId,
        target: Target,
        metadata: BTreeMap<String, String>,
    ) -> Result<SessionRecord, Failure> {
        self.edit(|state| {
            state.calls.push(Call::Open(operation.clone()));
            if state
                .watermarks
                .get(&operation.namespace)
                .is_some_and(|through| operation.sequence <= *through)
            {
                return Err(failure(Some("operation_retired")));
            }
            let record = if let Some(record) = state.records.get(&key(&operation)) {
                assert_eq!(record.target, target, "duplicate operation changed target");
                assert_eq!(
                    record.metadata, metadata,
                    "duplicate operation changed offer"
                );
                record.clone()
            } else {
                create_record(state, &operation, target, metadata)
            };
            if std::mem::take(&mut state.lose_next_open) {
                Err(failure(None))
            } else {
                Ok(record)
            }
        })
    }
    async fn query(&self, operation: SessionOperationId) -> Result<Option<SessionRecord>, Failure> {
        self.edit(|state| {
            state.calls.push(Call::Query(operation.clone()));
            if let Some(reply) = state.query_replies.pop_front() {
                return match reply {
                    QueryReply::Missing => Ok(None),
                    QueryReply::Record(record) => Ok(Some(record)),
                    QueryReply::Retired => Err(failure(Some("operation_retired"))),
                };
            }
            if state
                .watermarks
                .get(&operation.namespace)
                .is_some_and(|through| operation.sequence <= *through)
            {
                Err(failure(Some("operation_retired")))
            } else {
                Ok(state.records.get(&key(&operation)).cloned())
            }
        })
    }
    async fn close(&self, id: &str) -> Result<(), Failure> {
        self.edit(|state| {
            state.calls.push(Call::Close(id.to_owned()));
            let record = state
                .records
                .values_mut()
                .find(|record| record.id == id)
                .expect("driver attempted to close an unowned/unknown session");
            record.status = SessionStatus::Closed;
            Ok(())
        })
    }
    async fn retire(&self, namespace: &str, sequence: u64) -> Result<(), Failure> {
        self.edit(|state| {
            state.calls.push(Call::Retire(namespace.into(), sequence));
            if let Some(intent) = state.delayed_open.take() {
                assert_eq!(intent.handle.operation.namespace, namespace);
                assert!(intent.handle.operation.sequence <= sequence);
                create_record(
                    state,
                    &intent.handle.operation,
                    intent.target,
                    intent.metadata,
                );
            }
            if state
                .records
                .iter()
                .any(|((ns, seq), record)| ns == namespace && *seq <= sequence && active(record))
            {
                return Err(failure(Some("operation_active")));
            }
            let through = state.watermarks.entry(namespace.into()).or_default();
            *through = (*through).max(sequence);
            state
                .records
                .retain(|(ns, seq), _| ns != namespace || *seq > sequence);
            if std::mem::take(&mut state.lose_next_retire) {
                Err(failure(None))
            } else {
                Ok(())
            }
        })
    }
}

struct TempRoot(PathBuf);
impl TempRoot {
    fn new() -> Self {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let nonce = TransferOffer::new("fixture".into(), 0, "0".repeat(64))
            .unwrap()
            .id;
        let path = std::env::temp_dir().join(format!(
            "centeral-operation-driver-{}-{}-{nonce}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).expect("exclusive temporary journal root");
        Self(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempRoot {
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
fn target() -> Target {
    Target::AccountDevice {
        public_key: "c".repeat(64),
        device_id: "d".repeat(64),
    }
}
fn offer() -> TransferOffer {
    TransferOffer::new("owned-synthetic.txt".into(), 7, "e".repeat(64)).unwrap()
}
async fn open_journal(root: &TempRoot, scope: &Scope) -> Journal {
    Journal::open(root.path().to_path_buf(), scope.clone())
        .await
        .expect("open journal")
}
async fn recover_journal(root: &TempRoot, scope: &Scope) -> Journal {
    Journal::recover(root.path().to_path_buf(), scope.account_id.clone())
        .await
        .expect("recover journal")
        .expect("journal survived restart")
}
async fn admit_offer(
    journal: &Journal,
    api: &ScriptApi,
    scope: &Scope,
    offer: &TransferOffer,
) -> Result<(Handle, SessionRecord), String> {
    admit(
        journal,
        api,
        scope,
        offer.id.clone(),
        target(),
        offer.metadata().unwrap(),
    )
    .await
}
async fn unresolved_offer(
    journal: &Journal,
    api: &ScriptApi,
    scope: &Scope,
    offer: &TransferOffer,
) -> Intent {
    api.edit(|state| state.lose_next_open = true);
    assert!(admit_offer(journal, api, scope, offer).await.is_err());
    journal
        .pending_for_transfer(&offer.id)
        .await
        .unwrap()
        .expect("lost response retains intent")
}
fn query(handle: &Handle) -> Call {
    Call::Query(handle.operation.clone())
}
fn retire(handle: &Handle) -> Call {
    Call::Retire(
        handle.operation.namespace.clone(),
        handle.operation.sequence,
    )
}

#[tokio::test]
async fn lost_open_is_recovered_after_restart_before_a_new_sequence_can_open() {
    let root = TempRoot::new();
    let owner = scope('1');
    let api = ScriptApi::new(&owner);
    let transfer = offer();
    let journal = open_journal(&root, &owner).await;
    let original = unresolved_offer(&journal, &api, &owner, &transfer).await;
    let original_session = api.record(&original.handle);
    assert!(
        admit_offer(&journal, &api, &owner, &transfer)
            .await
            .is_err()
    );
    assert_eq!(
        api.calls(),
        vec![Call::Open(original.handle.operation.clone())]
    );
    drop(journal);
    let journal = recover_journal(&root, &owner).await;
    api.clear_calls();
    settle_transfer(&journal, &api, &owner, &transfer.id)
        .await
        .unwrap();
    assert_eq!(
        api.calls(),
        vec![
            query(&original.handle),
            Call::Close(original_session.id),
            query(&original.handle),
            retire(&original.handle)
        ]
    );
    assert!(!journal.has_pending().await.unwrap());
    let (next, _) = admit_offer(&journal, &api, &owner, &transfer)
        .await
        .unwrap();
    assert_eq!(
        next.operation.namespace,
        original.handle.operation.namespace
    );
    assert_eq!(
        next.operation.sequence,
        original.handle.operation.sequence + 1
    );
    assert_eq!(api.edit(|state| state.created_sessions), 2);
    settle_all(&journal, &api, &owner).await.unwrap();
}

#[tokio::test]
async fn late_original_open_uses_three_rounds_without_opening_a_replacement() {
    let root = TempRoot::new();
    let owner = scope('1');
    let journal = open_journal(&root, &owner).await;
    let api = ScriptApi::new(&owner);
    let transfer = offer();
    // Admission intent is durable, but the original request has not reached the Provider.
    let original = journal
        .begin(
            transfer.id.clone(),
            target(),
            transfer.metadata().unwrap(),
            owner.clone(),
        )
        .await
        .unwrap();
    api.edit(|state| state.delayed_open = Some(original.clone()));
    settle_transfer(&journal, &api, &owner, &transfer.id)
        .await
        .unwrap();
    assert_eq!(
        api.calls(),
        vec![
            query(&original.handle),
            retire(&original.handle),
            query(&original.handle),
            Call::Close("owned-fixture-session-1".into()),
            query(&original.handle),
            retire(&original.handle)
        ]
    );
    assert_eq!(api.edit(|state| state.created_sessions), 1);
    assert!(!journal.has_pending().await.unwrap());
    assert_eq!(journal.receipts().await.unwrap().len(), 1);
}

#[tokio::test]
async fn lost_retire_reply_accepts_old_durable_barrier_after_restart_and_endpoint_change() {
    let root = TempRoot::new();
    let owner = scope('1');
    let replacement = scope('2');
    let journal = open_journal(&root, &owner).await;
    let api = ScriptApi::new(&owner);
    let transfer = offer();
    let (handle, _) = admit_offer(&journal, &api, &owner, &transfer)
        .await
        .unwrap();
    api.edit(|state| state.lose_next_retire = true);
    assert!(
        settle_transfer(&journal, &api, &owner, &transfer.id)
            .await
            .is_err()
    );
    let pending = journal.pending().await.unwrap().remove(0);
    assert_eq!(pending.retire_intent, Some(owner.clone()));
    drop(journal);
    let journal = recover_journal(&root, &owner).await;
    api.clear_calls();
    settle_transfer(&journal, &api, &replacement, &transfer.id)
        .await
        .unwrap();
    assert_eq!(
        api.calls(),
        vec![query(&handle)],
        "new endpoint must not manufacture the barrier with a mutation"
    );
    let receipts = journal.receipts().await.unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(
        receipts[0].evidence,
        RetirementEvidence::RetiredBarrierObserved
    );
    assert_eq!(receipts[0].intent.retire_intent, Some(owner));
    assert_eq!(receipts[0].proof_scope, replacement);
    assert!(!journal.has_pending().await.unwrap());
}

#[tokio::test]
async fn replacement_generation_missing_receipt_retains_unknown_open_without_mutating() {
    let root = TempRoot::new();
    let owner = scope('1');
    let replacement = scope('2');
    let journal = open_journal(&root, &owner).await;
    let original_api = ScriptApi::new(&owner);
    let transfer = offer();
    let original = unresolved_offer(&journal, &original_api, &owner, &transfer).await;
    drop(journal);
    let journal = recover_journal(&root, &owner).await;
    let replacement_api = ScriptApi::new(&replacement);
    assert!(
        settle_transfer(&journal, &replacement_api, &replacement, &transfer.id)
            .await
            .is_err()
    );
    assert_eq!(replacement_api.calls(), vec![query(&original.handle)]);
    replacement_api.assert_no_mutations();
    let retained = journal.pending().await.unwrap().remove(0);
    assert_eq!(retained.handle, original.handle);
    assert!(retained.retire_intent.is_none());
    assert!(active(&original_api.record(&original.handle)));
}

#[tokio::test]
async fn old_retired_barrier_can_close_an_unobserved_operation_after_restart() {
    let root = TempRoot::new();
    let owner = scope('1');
    let replacement = scope('2');
    let journal = open_journal(&root, &owner).await;
    let api = ScriptApi::new(&owner);
    let transfer = offer();
    let original = journal
        .begin(
            transfer.id.clone(),
            target(),
            transfer.metadata().unwrap(),
            owner.clone(),
        )
        .await
        .unwrap();
    api.edit(|state| state.lose_next_retire = true);
    assert!(
        settle_transfer(&journal, &api, &owner, &transfer.id)
            .await
            .is_err()
    );
    assert_eq!(
        api.calls(),
        vec![query(&original.handle), retire(&original.handle)]
    );
    let pending = journal.pending().await.unwrap().remove(0);
    assert!(pending.observed.is_none());
    assert_eq!(pending.retire_intent, Some(owner.clone()));
    drop(journal);
    let journal = recover_journal(&root, &owner).await;
    api.clear_calls();
    settle_transfer(&journal, &api, &replacement, &transfer.id)
        .await
        .unwrap();
    assert_eq!(api.calls(), vec![query(&original.handle)]);
    assert_eq!(api.edit(|state| state.created_sessions), 0);
    let receipt = journal.receipts().await.unwrap().remove(0);
    assert!(receipt.intent.observed.is_none());
    assert_eq!(receipt.intent.retire_intent, Some(owner));
    assert_eq!(receipt.evidence, RetirementEvidence::RetiredBarrierObserved);
    assert!(!journal.has_pending().await.unwrap());
}

#[tokio::test]
async fn old_retire_intent_with_new_history_missing_is_not_a_barrier() {
    let root = TempRoot::new();
    let owner = scope('1');
    let replacement = scope('2');
    let journal = open_journal(&root, &owner).await;
    let old_api = ScriptApi::new(&owner);
    let transfer = offer();
    let original = journal
        .begin(
            transfer.id.clone(),
            target(),
            transfer.metadata().unwrap(),
            owner.clone(),
        )
        .await
        .unwrap();
    old_api.edit(|state| state.lose_next_retire = true);
    assert!(
        settle_transfer(&journal, &old_api, &owner, &transfer.id)
            .await
            .is_err()
    );
    drop(journal);
    let journal = recover_journal(&root, &owner).await;
    let new_api = ScriptApi::new(&replacement);
    assert!(
        settle_transfer(&journal, &new_api, &replacement, &transfer.id)
            .await
            .is_err()
    );
    assert_eq!(new_api.calls(), vec![query(&original.handle)]);
    new_api.assert_no_mutations();
    let pending = journal.pending().await.unwrap().remove(0);
    assert_eq!(pending.handle, original.handle);
    assert_eq!(pending.retire_intent, Some(owner));
    assert!(journal.receipts().await.unwrap().is_empty());
}

#[tokio::test]
async fn retired_response_without_durable_retire_intent_is_not_closure() {
    let root = TempRoot::new();
    let owner = scope('1');
    let journal = open_journal(&root, &owner).await;
    let api = ScriptApi::new(&owner);
    let transfer = offer();
    let original = unresolved_offer(&journal, &api, &owner, &transfer).await;
    api.clear_calls();
    api.edit(|state| state.query_replies.push_back(QueryReply::Retired));
    assert!(
        settle_transfer(&journal, &api, &scope('2'), &transfer.id)
            .await
            .is_err()
    );
    assert_eq!(api.calls(), vec![query(&original.handle)]);
    api.assert_no_mutations();
    assert!(journal.has_pending().await.unwrap());
    assert!(journal.receipts().await.unwrap().is_empty());
}

#[tokio::test]
async fn replacement_generation_exact_immutable_record_allows_cleanup() {
    let root = TempRoot::new();
    let owner = scope('1');
    let replacement = scope('2');
    let journal = open_journal(&root, &owner).await;
    let api = ScriptApi::new(&owner);
    let transfer = offer();
    let original = unresolved_offer(&journal, &api, &owner, &transfer).await;
    let session = api.record(&original.handle);
    drop(journal);
    let journal = recover_journal(&root, &owner).await;
    api.clear_calls();
    settle_transfer(&journal, &api, &replacement, &transfer.id)
        .await
        .unwrap();
    assert_eq!(
        api.calls(),
        vec![
            query(&original.handle),
            Call::Close(session.id),
            query(&original.handle),
            retire(&original.handle)
        ]
    );
    let receipt = journal.receipts().await.unwrap().remove(0);
    assert_eq!(receipt.intent.verified_scope, Some(replacement.clone()));
    assert_eq!(receipt.intent.retire_intent, Some(replacement));
}

#[tokio::test]
async fn observed_session_disappearance_is_not_retired_even_in_original_generation() {
    let root = TempRoot::new();
    let owner = scope('1');
    let journal = open_journal(&root, &owner).await;
    let api = ScriptApi::new(&owner);
    let transfer = offer();
    let (handle, session) = admit_offer(&journal, &api, &owner, &transfer)
        .await
        .unwrap();
    api.clear_calls();
    api.edit(|state| state.query_replies.push_back(QueryReply::Missing));
    assert!(
        settle_transfer(&journal, &api, &owner, &transfer.id)
            .await
            .is_err()
    );
    assert_eq!(api.calls(), vec![query(&handle)]);
    api.assert_no_mutations();
    assert_eq!(
        journal.pending().await.unwrap()[0].observed.as_ref(),
        Some(&session)
    );
    assert!(journal.receipts().await.unwrap().is_empty());
}

#[tokio::test]
async fn changed_immutable_receipts_cannot_close_or_retire_any_session() {
    for mutation in 0..6 {
        let root = TempRoot::new();
        let owner = scope('1');
        let journal = open_journal(&root, &owner).await;
        let api = ScriptApi::new(&owner);
        let transfer = offer();
        let (handle, original) = admit_offer(&journal, &api, &owner, &transfer)
            .await
            .unwrap();
        let mut changed = original.clone();
        match mutation {
            0 => changed.id.push_str("-replacement"),
            1 => changed.created_at += 1,
            2 => {
                changed
                    .metadata
                    .insert("unexpected".into(), "changed".into());
            }
            3 => {
                changed.target = Target::Device {
                    device_id: "f".repeat(64),
                }
            }
            4 => changed.owner_app = "another.fixture.app".into(),
            5 => changed.protocol = "another.fixture.protocol".into(),
            _ => unreachable!(),
        }
        api.clear_calls();
        api.edit(|state| state.query_replies.push_back(QueryReply::Record(changed)));
        assert!(
            settle_transfer(&journal, &api, &scope('2'), &transfer.id)
                .await
                .is_err(),
            "mutation {mutation}"
        );
        assert_eq!(api.calls(), vec![query(&handle)], "mutation {mutation}");
        api.assert_no_mutations();
        let retained = journal.pending().await.unwrap().remove(0);
        assert_eq!(
            retained.observed,
            Some(original),
            "first exact receipt remains owned for mutation {mutation}"
        );
        assert!(retained.retire_intent.is_none());
        assert!(journal.receipts().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn first_queried_record_with_wrong_offer_is_retained_but_never_trusted() {
    let root = TempRoot::new();
    let owner = scope('1');
    let journal = open_journal(&root, &owner).await;
    let api = ScriptApi::new(&owner);
    let transfer = offer();
    let original = unresolved_offer(&journal, &api, &owner, &transfer).await;
    let mut changed = api.record(&original.handle);
    changed.metadata = offer().metadata().unwrap();
    api.clear_calls();
    api.edit(|state| {
        state
            .query_replies
            .push_back(QueryReply::Record(changed.clone()))
    });
    assert!(
        settle_transfer(&journal, &api, &scope('2'), &transfer.id)
            .await
            .is_err()
    );
    assert_eq!(api.calls(), vec![query(&original.handle)]);
    api.assert_no_mutations();
    let retained = journal.pending().await.unwrap().remove(0);
    assert_eq!(retained.observed, Some(changed));
    assert!(retained.verified_scope.is_none());
    assert!(retained.retire_intent.is_none());
}

#[tokio::test]
async fn closing_one_lane_preserves_other_active_lanes_and_their_sequences() {
    let root = TempRoot::new();
    let owner = scope('1');
    let journal = open_journal(&root, &owner).await;
    let api = ScriptApi::new(&owner);
    let first = offer();
    let second = offer();
    let (first_handle, first_session) = admit_offer(&journal, &api, &owner, &first).await.unwrap();
    let (second_handle, second_session) =
        admit_offer(&journal, &api, &owner, &second).await.unwrap();
    assert_ne!(first_handle.lane, second_handle.lane);
    assert_ne!(
        first_handle.operation.namespace,
        second_handle.operation.namespace
    );
    api.clear_calls();
    settle_transfer(&journal, &api, &owner, &first.id)
        .await
        .unwrap();
    assert_eq!(
        api.calls(),
        vec![
            query(&first_handle),
            Call::Close(first_session.id),
            query(&first_handle),
            retire(&first_handle)
        ]
    );
    let pending = journal.pending().await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].handle, second_handle);
    assert_eq!(api.record(&second_handle), second_session);
    assert!(active(&second_session));
    let (resumed, _) = admit_offer(&journal, &api, &owner, &first).await.unwrap();
    assert_eq!(
        resumed.operation.namespace,
        first_handle.operation.namespace
    );
    assert_eq!(
        resumed.operation.sequence,
        first_handle.operation.sequence + 1
    );
    assert_eq!(
        journal
            .pending_for_transfer(&second.id)
            .await
            .unwrap()
            .unwrap()
            .handle,
        second_handle
    );
    settle_all(&journal, &api, &owner).await.unwrap();
    assert!(!journal.has_pending().await.unwrap());
}

#[tokio::test]
async fn wrong_live_account_or_device_prevents_admission_and_cleanup_mutations() {
    for changed_account in [true, false] {
        let root = TempRoot::new();
        let owner = scope('1');
        let journal = open_journal(&root, &owner).await;
        let api = ScriptApi::new(&owner);
        let transfer = offer();
        let (handle, _) = admit_offer(&journal, &api, &owner, &transfer)
            .await
            .unwrap();
        api.clear_calls();
        api.edit(|state| {
            if changed_account {
                state.account = "f".repeat(64);
            } else {
                state.device = "f".repeat(64);
            }
        });
        assert!(
            settle_transfer(&journal, &api, &owner, &transfer.id)
                .await
                .is_err()
        );
        assert!(admit_offer(&journal, &api, &owner, &offer()).await.is_err());
        assert!(api.calls().is_empty());
        let pending = journal.pending().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].handle, handle);
        assert!(pending[0].retire_intent.is_none());
    }
}

struct DamagedJournal {
    state_path: PathBuf,
    next_path: PathBuf,
    original_state: Vec<u8>,
    incomplete_next: Vec<u8>,
}
impl DamagedJournal {
    fn inject(root: &TempRoot) -> Self {
        use std::io::Write;
        let state_path = root.path().join("operations/state.json");
        let next_path = root.path().join("operations/state.next");
        let original_state = std::fs::read(&state_path).unwrap();
        let incomplete_next = br#"{"version":1,"lanes":["#.to_vec();
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&next_path)
            .expect("fixture must not overwrite any existing journal successor");
        file.write_all(&incomplete_next).unwrap();
        file.sync_all().unwrap();
        Self {
            state_path,
            next_path,
            original_state,
            incomplete_next,
        }
    }
    fn assert_preserved(&self) {
        assert_eq!(
            std::fs::read(&self.state_path).unwrap(),
            self.original_state
        );
        assert_eq!(
            std::fs::read(&self.next_path).unwrap(),
            self.incomplete_next
        );
    }
}

async fn assert_storage_debt(
    journal: &Journal,
    damage: &DamagedJournal,
    handle: &Handle,
    error: &str,
) {
    assert!(
        error.contains("File-operation journal is incomplete or invalid"),
        "original storage failure lost: {error}"
    );
    assert!(
        error.contains("close-only"),
        "storage cleanup was not reported as unresolved: {error}"
    );
    assert!(
        journal.has_pending().await.unwrap(),
        "closing a session cannot discharge uncertain persistence"
    );
    assert!(
        journal.pending().await.is_err(),
        "ordinary journal use remains blocked on reconciliation"
    );
    let retained = journal.cleanup_candidates().await.unwrap();
    assert!(retained.iter().any(|candidate| &candidate.handle == handle));
    assert!(
        retained
            .iter()
            .all(|candidate| candidate.retire_intent.is_none())
    );
    damage.assert_preserved();
}

#[tokio::test]
async fn damaged_successor_closes_verified_session_without_retiring_or_clearing_debt() {
    for replacement_generation in [false, true] {
        let root = TempRoot::new();
        let owner = scope('1');
        let current = if replacement_generation {
            scope('2')
        } else {
            owner.clone()
        };
        let journal = open_journal(&root, &owner).await;
        let api = ScriptApi::new(&owner);
        let transfer = offer();
        let (handle, session) = admit_offer(&journal, &api, &owner, &transfer)
            .await
            .unwrap();
        let damage = DamagedJournal::inject(&root);
        api.clear_calls();
        let error = settle_transfer(&journal, &api, &current, &transfer.id)
            .await
            .unwrap_err();
        assert_eq!(
            api.calls(),
            vec![query(&handle), Call::Close(session.id.clone())]
        );
        assert_eq!(api.record(&handle).status, SessionStatus::Closed);
        assert_storage_debt(&journal, &damage, &handle, &error).await;
        assert_eq!(
            journal.cleanup_candidates().await.unwrap()[0].observed,
            Some(session)
        );
    }
}

#[tokio::test]
async fn damaged_successor_missing_query_closes_known_id_only_on_original_generation() {
    let root = TempRoot::new();
    let owner = scope('1');
    let journal = open_journal(&root, &owner).await;
    let api = ScriptApi::new(&owner);
    let transfer = offer();
    let (handle, session) = admit_offer(&journal, &api, &owner, &transfer)
        .await
        .unwrap();
    let damage = DamagedJournal::inject(&root);
    api.clear_calls();
    api.edit(|state| state.query_replies.push_back(QueryReply::Missing));
    let error = settle_all(&journal, &api, &owner).await.unwrap_err();
    assert_eq!(api.calls(), vec![query(&handle), Call::Close(session.id)]);
    assert_eq!(api.record(&handle).status, SessionStatus::Closed);
    assert_storage_debt(&journal, &damage, &handle, &error).await;
}

#[tokio::test]
async fn damaged_successor_replacement_missing_receipt_does_not_close_known_id() {
    let root = TempRoot::new();
    let owner = scope('1');
    let journal = open_journal(&root, &owner).await;
    let api = ScriptApi::new(&owner);
    let transfer = offer();
    let (handle, _) = admit_offer(&journal, &api, &owner, &transfer)
        .await
        .unwrap();
    let damage = DamagedJournal::inject(&root);
    api.clear_calls();
    api.edit(|state| state.query_replies.push_back(QueryReply::Missing));
    let error = settle_all(&journal, &api, &scope('2')).await.unwrap_err();
    assert_eq!(api.calls(), vec![query(&handle)]);
    api.assert_no_mutations();
    assert!(active(&api.record(&handle)));
    assert_storage_debt(&journal, &damage, &handle, &error).await;
}

#[tokio::test]
async fn damaged_successor_replacement_changed_receipt_cannot_authorize_close() {
    for different_id in [false, true] {
        let root = TempRoot::new();
        let owner = scope('1');
        let journal = open_journal(&root, &owner).await;
        let api = ScriptApi::new(&owner);
        let transfer = offer();
        let (handle, original) = admit_offer(&journal, &api, &owner, &transfer)
            .await
            .unwrap();
        let mut changed = original.clone();
        if different_id {
            changed.id.push_str("-replacement");
        } else {
            changed.metadata = offer().metadata().unwrap();
        }
        let damage = DamagedJournal::inject(&root);
        api.clear_calls();
        api.edit(|state| state.query_replies.push_back(QueryReply::Record(changed)));
        let error = settle_transfer(&journal, &api, &scope('2'), &transfer.id)
            .await
            .unwrap_err();
        assert_eq!(api.calls(), vec![query(&handle)]);
        api.assert_no_mutations();
        assert_storage_debt(&journal, &damage, &handle, &error).await;
        assert_eq!(api.record(&handle), original);
    }
}

#[tokio::test]
async fn damaged_successor_unknown_open_can_close_exact_query_without_claiming_persistence() {
    let root = TempRoot::new();
    let owner = scope('1');
    let journal = open_journal(&root, &owner).await;
    let api = ScriptApi::new(&owner);
    let transfer = offer();
    let original = unresolved_offer(&journal, &api, &owner, &transfer).await;
    let session = api.record(&original.handle);
    let damage = DamagedJournal::inject(&root);
    api.clear_calls();
    let error = settle_transfer(&journal, &api, &scope('2'), &transfer.id)
        .await
        .unwrap_err();
    assert_eq!(
        api.calls(),
        vec![query(&original.handle), Call::Close(session.id)]
    );
    assert_storage_debt(&journal, &damage, &original.handle, &error).await;
    assert!(
        journal.cleanup_candidates().await.unwrap()[0]
            .observed
            .is_none(),
        "close-only cleanup must not pretend its observation became durable"
    );
}

#[tokio::test]
async fn damaged_successor_identity_change_preserves_storage_cause_without_any_rpc() {
    for changed_account in [true, false] {
        let root = TempRoot::new();
        let owner = scope('1');
        let journal = open_journal(&root, &owner).await;
        let api = ScriptApi::new(&owner);
        let transfer = offer();
        let (handle, session) = admit_offer(&journal, &api, &owner, &transfer)
            .await
            .unwrap();
        let damage = DamagedJournal::inject(&root);
        api.clear_calls();
        api.edit(|state| {
            if changed_account {
                state.account = "f".repeat(64);
            } else {
                state.device = "f".repeat(64);
            }
        });
        let error = settle_all(&journal, &api, &owner).await.unwrap_err();
        assert!(
            api.calls().is_empty(),
            "identity mismatch must stop before querying session ownership"
        );
        assert!(
            error.contains("account or device changed"),
            "identity failure was lost: {error}"
        );
        assert_storage_debt(&journal, &damage, &handle, &error).await;
        assert_eq!(api.record(&handle), session);
    }
}

#[tokio::test]
async fn guarded_admission_already_stopped_does_not_allocate_or_poll_identity() {
    let root = TempRoot::new();
    let owner = scope('1');
    let journal = open_journal(&root, &owner).await;
    let api = ScriptApi::new(&owner);
    let transfer = offer();
    let before = std::fs::read(root.path().join("operations/state.json")).unwrap();
    let stop = AtomicBool::new(true);
    let error = admit_guarded(
        &journal,
        &api,
        &owner,
        transfer.id.clone(),
        target(),
        transfer.metadata().unwrap(),
        &stop,
    )
    .await
    .unwrap_err();
    assert!(error.contains("shutting down"));
    assert!(api.calls().is_empty());
    assert_eq!(api.edit(|state| state.identity_polls), 0);
    assert!(!journal.has_pending().await.unwrap());
    assert!(journal.pending().await.unwrap().is_empty());
    assert_eq!(
        std::fs::read(root.path().join("operations/state.json")).unwrap(),
        before
    );
    assert!(!root.path().join("operations/state.next").exists());
}

#[tokio::test]
async fn stop_during_second_identity_poll_retains_durable_intent_without_open_rpc() {
    let root = TempRoot::new();
    let owner = scope('1');
    let journal = open_journal(&root, &owner).await;
    let api = ScriptApi::new(&owner);
    let transfer = offer();
    let stop = Arc::new(AtomicBool::new(false));
    api.edit(|state| state.stop_on_identity = Some((2, stop.clone())));
    let error = admit_guarded(
        &journal,
        &api,
        &owner,
        transfer.id.clone(),
        target(),
        transfer.metadata().unwrap(),
        stop.as_ref(),
    )
    .await
    .unwrap_err();
    assert!(stop.load(Ordering::SeqCst));
    assert_eq!(api.edit(|state| state.identity_polls), 2);
    assert!(error.contains("stopped before session admission"));
    assert!(
        api.calls().is_empty(),
        "stop must prevent the first Open dispatch"
    );
    assert_eq!(api.edit(|state| state.created_sessions), 0);
    let pending = journal.pending().await.unwrap();
    assert_eq!(pending.len(), 1);
    let intent = &pending[0];
    assert_eq!(intent.transfer_id, transfer.id);
    assert_eq!(intent.metadata, transfer.metadata().unwrap());
    assert_eq!(intent.target, target());
    assert!(intent.observed.is_none());
    assert!(intent.retire_intent.is_none());
    assert!(journal.has_pending().await.unwrap());
    drop(journal);
    let journal = recover_journal(&root, &owner).await;
    assert_eq!(
        journal.pending().await.unwrap(),
        pending,
        "stop leaves the exact durable operation for recovery"
    );
    settle_all(&journal, &api, &owner).await.unwrap();
    assert_eq!(
        api.calls(),
        vec![query(&intent.handle), retire(&intent.handle)]
    );
    assert_eq!(api.edit(|state| state.created_sessions), 0);
    assert!(!journal.has_pending().await.unwrap());
    assert!(
        stop.load(Ordering::SeqCst),
        "cleanup must not re-enable admission"
    );
}

#[tokio::test]
async fn distinct_offer_capacity_and_exact_terminal_cleanup_preserve_other_lane() {
    let root=TempRoot::new(); let owner=scope('1');
    let journal=open_journal(&root,&owner).await; let api=ScriptApi::new(&owner);
    let old=offer(); let other=offer(); let fresh=offer();
    let (old_handle,old_session)=admit_offer(&journal,&api,&owner,&old).await.unwrap();
    // The pre-existing blanket has_pending check would reject fresh here.
    assert!(journal.has_pending().await.unwrap());
    let capacity=journal.admission_capacity(&owner,&fresh.id).unwrap();
    assert_eq!((capacity.pending,capacity.exhausted,capacity.free),(1,0,3));
    assert!(journal.admission_capacity(&owner,&old.id).is_err());
    let (other_handle,other_session)=admit_offer(&journal,&api,&owner,&other).await.unwrap();
    assert_ne!(old_handle.lane,other_handle.lane);
    let retained=journal.pending_for_transfer(&old.id).await.unwrap().unwrap();
    api.clear_calls();
    settle_exact_retained(&journal,&api,&owner,&retained).await.unwrap();
    assert_eq!(api.calls(),vec![query(&old_handle),Call::Close(old_session.id),query(&old_handle),retire(&old_handle)]);
    assert_eq!(api.record(&other_handle),other_session);
    let capacity=journal.admission_capacity(&owner,&fresh.id).unwrap();
    assert_eq!((capacity.pending,capacity.exhausted,capacity.free),(1,0,3));
    let (fresh_handle,_)=admit_offer(&journal,&api,&owner,&fresh).await.unwrap();
    assert_eq!(fresh_handle.lane,old_handle.lane);
    assert_eq!(fresh_handle.operation.sequence,old_handle.operation.sequence+1);
}

#[tokio::test]
async fn exact_cleanup_missing_history_keeps_its_lane_and_does_not_touch_other() {
    let root=TempRoot::new(); let owner=scope('1');
    let journal=open_journal(&root,&owner).await; let api=ScriptApi::new(&owner);
    let old=offer();let other=offer();let fresh=offer();
    let (old_handle,_)=admit_offer(&journal,&api,&owner,&old).await.unwrap();
    let (other_handle,other_session)=admit_offer(&journal,&api,&owner,&other).await.unwrap();
    let old_intent=journal.pending_for_transfer(&old.id).await.unwrap().unwrap();
    api.clear_calls();api.edit(|state|state.query_replies.push_back(QueryReply::Missing));
    assert!(settle_exact_retained(&journal,&api,&scope('2'),&old_intent).await.is_err());
    assert_eq!(api.calls(),vec![query(&old_handle)]);
    assert!(journal.pending_for_transfer(&old.id).await.unwrap().is_some());
    assert_eq!(api.record(&other_handle),other_session);
    let c=journal.admission_capacity(&owner,&fresh.id).unwrap();assert_eq!((c.pending,c.free),(2,2));
}

#[tokio::test]
async fn capacity_is_explicit_and_bounds_all_four_pending_namespaces() {
    let root=TempRoot::new();let owner=scope('1');let journal=open_journal(&root,&owner).await;
    let api=ScriptApi::new(&owner);
    for _ in 0..4{let offered=offer();admit_offer(&journal,&api,&owner,&offered).await.unwrap();}
    let next=offer();let c=journal.admission_capacity(&owner,&next.id).unwrap();
    assert_eq!((c.pending,c.exhausted,c.free),(4,0,0));
    api.clear_calls();
    let err=admit_offer(&journal,&api,&owner,&next).await.unwrap_err();
    assert_eq!(err,"File-operation lanes unavailable: 4 pending, 0 exhausted, 0 free");
    assert!(api.calls().is_empty());
}
