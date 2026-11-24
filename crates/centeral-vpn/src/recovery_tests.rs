//! Fault scripts exercise the production recovery driver and real temporary journal.
//! No second recovery model, Provider process, network, helper, route, or child is created.
use super::*;
use crate::client::Request;
use centeral_sdk::protocol::{SessionTransport, Target};
use centeral_sdk::vpn::{ExitDestinationPolicy, PROTOCOL};
use std::{
    collections::{BTreeMap, VecDeque},
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    sync::Mutex,
};

const APP: &str = "com.smallthingz.centeral.network.qa";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Call {
    Identity,
    Underlay(UnderlayQuery),
    Watermark(UnderlayRetirementQuery),
    Session(SessionOperationId),
    Stop(LeaseBinding),
    Close(String),
    RetireUnderlay(RetireUnderlayOperationsThrough),
    RetireSession(SessionOperationId),
}
enum Reply {
    Identity(Result<UnderlayProviderIdentity, RpcError>),
    Underlay(Result<Option<UnderlayStatus>, RpcError>),
    Watermark(Result<u64, RpcError>),
    Session(Result<Option<SessionRecord>, RpcError>),
    Stopped(Result<UnderlayStatus, RpcError>),
    Unit(Result<(), RpcError>),
}
struct Step(Call, Reply);
struct Script {
    expected: VecDeque<Step>,
    actual: Vec<Call>,
}
struct Api {
    app: String,
    script: Mutex<Script>,
}
impl Api {
    fn new(steps: Vec<Step>) -> Self {
        Self {
            app: APP.into(),
            script: Mutex::new(Script {
                expected: steps.into(),
                actual: Vec::new(),
            }),
        }
    }
    fn take(&self, call: Call) -> Reply {
        let mut script = self.script.lock().unwrap();
        script.actual.push(call.clone());
        let Step(expected, reply) = script
            .expected
            .pop_front()
            .unwrap_or_else(|| panic!("unexpected RPC: {call:?}"));
        assert_eq!(
            call, expected,
            "recovery must use the exact retained binding and order"
        );
        reply
    }
    fn done(&self) {
        assert!(
            self.script.lock().unwrap().expected.is_empty(),
            "expected RPCs were not reached"
        );
    }
    fn read_only(&self) {
        assert!(
            self.script
                .lock()
                .unwrap()
                .actual
                .iter()
                .all(|call| matches!(
                    call,
                    Call::Identity | Call::Underlay(_) | Call::Watermark(_) | Call::Session(_)
                ))
        );
    }
}
impl RecoveryApi for Api {
    fn app_id(&self) -> &str {
        &self.app
    }
    async fn identity(&self) -> Result<UnderlayProviderIdentity, RpcError> {
        match self.take(Call::Identity) {
            Reply::Identity(reply) => reply,
            _ => panic!("wrong scripted reply"),
        }
    }
    async fn session(
        &self,
        operation: SessionOperationId,
    ) -> Result<Option<SessionRecord>, RpcError> {
        match self.take(Call::Session(operation)) {
            Reply::Session(reply) => reply,
            _ => panic!("wrong scripted reply"),
        }
    }
    async fn underlay(&self, query: UnderlayQuery) -> Result<Option<UnderlayStatus>, RpcError> {
        match self.take(Call::Underlay(query)) {
            Reply::Underlay(reply) => reply,
            _ => panic!("wrong scripted reply"),
        }
    }
    async fn underlay_retired(&self, query: UnderlayRetirementQuery) -> Result<u64, RpcError> {
        match self.take(Call::Watermark(query)) {
            Reply::Watermark(reply) => reply,
            _ => panic!("wrong scripted reply"),
        }
    }
    async fn stop_underlay(&self, binding: LeaseBinding) -> Result<UnderlayStatus, RpcError> {
        match self.take(Call::Stop(binding)) {
            Reply::Stopped(reply) => reply,
            _ => panic!("wrong scripted reply"),
        }
    }
    async fn close_session(&self, id: &str) -> Result<(), RpcError> {
        match self.take(Call::Close(id.into())) {
            Reply::Unit(reply) => reply,
            _ => panic!("wrong scripted reply"),
        }
    }
    async fn retire_underlay(
        &self,
        request: RetireUnderlayOperationsThrough,
    ) -> Result<(), RpcError> {
        match self.take(Call::RetireUnderlay(request)) {
            Reply::Unit(reply) => reply,
            _ => panic!("wrong scripted reply"),
        }
    }
    async fn retire_session(&self, operation: &SessionOperationId) -> Result<(), RpcError> {
        match self.take(Call::RetireSession(operation.clone())) {
            Reply::Unit(reply) => reply,
            _ => panic!("wrong scripted reply"),
        }
    }
}

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).unwrap();
        let nonce = nonce
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let path = std::env::temp_dir().join(format!("centeral-vpn-recovery-test-{nonce}"));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        Self(path)
    }
    fn open(&self) -> OwnedAdmissionJournal {
        OwnedAdmissionJournal::open(&self.0).unwrap()
    }
    fn state(&self) -> Vec<u8> {
        std::fs::read(self.0.join("admission.json")).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn request() -> Request {
    Request {
        own_account: "a".repeat(64),
        owner_epoch: 7,
        exit_account: "b".repeat(64),
        exit_device: "c".repeat(64),
        access: ExitDestinationPolicy::InternetOnly,
        system_dns: None,
    }
}
fn provider() -> ProviderBinding {
    ProviderBinding {
        identity: UnderlayProviderIdentity {
            provider_instance_id: "d".repeat(64),
            provider_generation: 9,
            account_id: "a".repeat(64),
            provider_uid: 1000,
            provider_pid: 1001,
        },
        app_id: APP.into(),
    }
}
async fn bound(journal: &OwnedAdmissionJournal) -> PendingRecord {
    journal
        .allocate_bound(&request(), &provider())
        .await
        .unwrap();
    journal.pending().await.unwrap().unwrap()
}
fn session(pending: &PendingRecord, status: SessionStatus) -> SessionRecord {
    SessionRecord {
        id: "owned-vpn-session".into(),
        owner_app: APP.into(),
        target: Target::AccountDevice {
            public_key: pending.exit_account.clone(),
            device_id: pending.exit_device.clone(),
        },
        protocol: PROTOCOL.into(),
        transport: SessionTransport::Datagram,
        status,
        metadata: BTreeMap::new(),
        created_at: 123,
    }
}
fn underlay(pending: &PendingRecord, phase: UnderlayPhase) -> UnderlayStatus {
    let provider = pending.provider.as_ref().unwrap();
    UnderlayStatus {
        binding: LeaseBinding {
            provider_instance_id: provider.identity.provider_instance_id.clone(),
            provider_generation: provider.identity.provider_generation,
            account_id: provider.identity.account_id.clone(),
            session_id: "owned-vpn-session".into(),
            owner_app_id: APP.into(),
            peer_account_id: pending.exit_account.clone(),
            peer_id: pending.exit_device.clone(),
            operation_id: pending.operation.clone(),
            lease_id: "owned-vpn-lease".into(),
            underlay_epoch: 4,
            config_digest: "e".repeat(64),
        },
        phase,
        coverage_revision: 2,
        helper_bound: phase != UnderlayPhase::Closed,
        cleanup_pending: phase == UnderlayPhase::CleanupPending,
        diagnostics: Vec::new(),
    }
}
fn underlay_query(pending: &PendingRecord) -> UnderlayQuery {
    let identity = &pending.provider.as_ref().unwrap().identity;
    UnderlayQuery {
        provider_instance_id: identity.provider_instance_id.clone(),
        provider_generation: identity.provider_generation,
        operation_id: pending.operation.clone(),
    }
}
fn watermark(pending: &PendingRecord) -> UnderlayRetirementQuery {
    let identity = &pending.provider.as_ref().unwrap().identity;
    UnderlayRetirementQuery {
        provider_instance_id: identity.provider_instance_id.clone(),
        provider_generation: identity.provider_generation,
        namespace: pending.operation.namespace.clone(),
    }
}
fn retirement(pending: &PendingRecord) -> RetireUnderlayOperationsThrough {
    let identity = &pending.provider.as_ref().unwrap().identity;
    RetireUnderlayOperationsThrough {
        provider_instance_id: identity.provider_instance_id.clone(),
        provider_generation: identity.provider_generation,
        namespace: pending.operation.namespace.clone(),
        through: pending.operation.sequence,
    }
}
fn observations(
    pending: &PendingRecord,
    status: Option<UnderlayStatus>,
    through: u64,
    session: Result<Option<SessionRecord>, RpcError>,
) -> Vec<Step> {
    vec![
        Step(Call::Identity, Reply::Identity(Ok(provider().identity))),
        Step(
            Call::Underlay(underlay_query(pending)),
            Reply::Underlay(Ok(status)),
        ),
        Step(
            Call::Watermark(watermark(pending)),
            Reply::Watermark(Ok(through)),
        ),
        Step(
            Call::Session(pending.operation.clone()),
            Reply::Session(session),
        ),
    ]
}
fn underlay_fence(pending: &PendingRecord) -> Vec<Step> {
    vec![
        Step(
            Call::RetireUnderlay(retirement(pending)),
            Reply::Unit(Ok(())),
        ),
        Step(
            Call::Watermark(watermark(pending)),
            Reply::Watermark(Ok(pending.operation.sequence)),
        ),
    ]
}
fn session_fence(pending: &PendingRecord) -> Vec<Step> {
    vec![
        Step(
            Call::RetireSession(pending.operation.clone()),
            Reply::Unit(Ok(())),
        ),
        Step(
            Call::Session(pending.operation.clone()),
            Reply::Session(Err(RpcError::SessionRetired)),
        ),
    ]
}
fn closed(outcome: &RecoveryOutcome, pending: &PendingRecord) {
    assert_eq!(outcome.state, RecoveryState::Closed);
    assert_eq!(outcome.operation.as_ref(), Some(&pending.operation));
    assert_eq!(outcome.provider, pending.provider);
    assert!(outcome.local_network_and_admission_closed);
    assert!(
        !outcome.original_child_join_observed,
        "restart receipts cannot invent the prior Child::wait result"
    );
    assert!(
        outcome
            .evidence
            .as_ref()
            .unwrap()
            .admission_closed(&pending.operation)
    );
}

#[tokio::test]
async fn changed_provider_identity_rejects_all_mutations_and_preserves_journal() {
    for field in 0..5 {
        let fixture = Fixture::new();
        let journal = fixture.open();
        let pending = bound(&journal).await;
        let before = fixture.state();
        let mut changed = provider().identity;
        match field {
            0 => changed.provider_generation += 1,
            1 => changed.provider_instance_id = "f".repeat(64),
            2 => changed.account_id = "f".repeat(64),
            3 => changed.provider_uid += 1,
            4 => changed.provider_pid += 1,
            _ => unreachable!(),
        }
        let api = Api::new(vec![Step(Call::Identity, Reply::Identity(Ok(changed)))]);
        assert_eq!(
            recover_with(&api, &journal, true).await.unwrap_err(),
            RecoveryError::ProviderChanged
        );
        api.done();
        api.read_only();
        assert_eq!(journal.pending().await.unwrap(), Some(pending));
        assert_eq!(fixture.state(), before);
    }
}

#[tokio::test]
async fn wrong_app_and_legacy_unbound_intent_never_query_or_mutate_provider() {
    for legacy in [false, true] {
        let fixture = Fixture::new();
        let journal = fixture.open();
        if legacy {
            journal.allocate(&request()).await.unwrap();
        } else {
            bound(&journal).await;
        }
        let before = fixture.state();
        let mut api = Api::new(vec![]);
        if !legacy {
            api.app = "com.smallthingz.centeral.network".into();
        }
        assert_eq!(
            recover_with(&api, &journal, true).await.unwrap_err(),
            if legacy {
                RecoveryError::LegacyUnbound
            } else {
                RecoveryError::ProviderChanged
            }
        );
        api.done();
        api.read_only();
        assert_eq!(fixture.state(), before);
        assert!(journal.pending().await.unwrap().is_some());
    }
}

#[tokio::test]
async fn observe_only_preserves_live_resources_without_stop_close_or_retirement() {
    let fixture = Fixture::new();
    let journal = fixture.open();
    let pending = bound(&journal).await;
    let status = underlay(&pending, UnderlayPhase::Ready);
    let record = session(&pending, SessionStatus::Open);
    let api = Api::new(observations(
        &pending,
        Some(status.clone()),
        0,
        Ok(Some(record.clone())),
    ));
    let outcome = recover_with(&api, &journal, false).await.unwrap();
    assert_eq!(outcome.state, RecoveryState::Observed);
    assert!(!outcome.local_network_and_admission_closed);
    assert!(!outcome.original_child_join_observed);
    api.done();
    api.read_only();
    let saved = journal.pending().await.unwrap().unwrap();
    assert_eq!(saved.operation, pending.operation);
    assert_eq!(saved.recovery.underlay, Some(status));
    assert_eq!(saved.recovery.session, Some(record));
    assert!(!saved.recovery.disable_requested);
}

#[tokio::test]
async fn missing_queries_do_not_replay_and_only_explicit_disable_fences_holes() {
    let fixture = Fixture::new();
    let journal = fixture.open();
    let pending = bound(&journal).await;
    let observed = Api::new(observations(&pending, None, 0, Ok(None)));
    let outcome = recover_with(&observed, &journal, false).await.unwrap();
    assert_eq!(outcome.state, RecoveryState::Observed);
    observed.done();
    observed.read_only();
    assert!(
        !journal
            .pending()
            .await
            .unwrap()
            .unwrap()
            .recovery
            .disable_requested
    );
    let mut steps = observations(&pending, None, 0, Ok(None));
    steps.extend(underlay_fence(&pending));
    steps.extend(session_fence(&pending));
    let disabled = Api::new(steps);
    let outcome = recover_with(&disabled, &journal, true).await.unwrap();
    disabled.done();
    closed(&outcome, &pending);
    assert!(outcome.evidence.as_ref().unwrap().underlay.is_none());
    assert!(outcome.evidence.as_ref().unwrap().session.is_none());
    assert!(journal.pending().await.unwrap().is_none());
}

#[tokio::test]
async fn exact_stop_cleanup_pending_retains_operation_and_never_closes_or_retires_session() {
    let fixture = Fixture::new();
    let journal = fixture.open();
    let pending = bound(&journal).await;
    let live = underlay(&pending, UnderlayPhase::Ready);
    let waiting = underlay(&pending, UnderlayPhase::CleanupPending);
    let mut steps = observations(
        &pending,
        Some(live.clone()),
        0,
        Ok(Some(session(&pending, SessionStatus::Open))),
    );
    steps.push(Step(
        Call::Stop(live.binding),
        Reply::Stopped(Ok(waiting.clone())),
    ));
    steps.push(Step(
        Call::Underlay(underlay_query(&pending)),
        Reply::Underlay(Ok(Some(waiting.clone()))),
    ));
    let api = Api::new(steps);
    assert_eq!(
        recover_with(&api, &journal, true).await.unwrap_err(),
        RecoveryError::NetworkCleanupPending
    );
    api.done();
    let saved = journal.pending().await.unwrap().unwrap();
    assert_eq!(saved.operation, pending.operation);
    assert!(saved.recovery.disable_requested);
    assert_eq!(saved.recovery.underlay, Some(waiting));
    assert!(saved.recovery.underlay_retired_through.is_none());
    assert!(saved.recovery.session_retired.is_none());
    drop(journal);
    assert_eq!(fixture.open().pending().await.unwrap(), Some(saved));
}

#[tokio::test]
async fn exact_stop_closed_and_terminal_session_plus_both_barriers_prove_local_closure_only() {
    let fixture = Fixture::new();
    let journal = fixture.open();
    let pending = bound(&journal).await;
    let live = underlay(&pending, UnderlayPhase::Ready);
    let terminal_underlay = underlay(&pending, UnderlayPhase::Closed);
    let live_session = session(&pending, SessionStatus::Open);
    let terminal_session = session(&pending, SessionStatus::Closed);
    let mut steps = observations(
        &pending,
        Some(live.clone()),
        0,
        Ok(Some(live_session.clone())),
    );
    steps.push(Step(
        Call::Stop(live.binding),
        Reply::Stopped(Ok(terminal_underlay.clone())),
    ));
    steps.push(Step(
        Call::Underlay(underlay_query(&pending)),
        Reply::Underlay(Ok(Some(terminal_underlay.clone()))),
    ));
    steps.push(Step(Call::Close(live_session.id), Reply::Unit(Ok(()))));
    steps.push(Step(
        Call::Session(pending.operation.clone()),
        Reply::Session(Ok(Some(terminal_session.clone()))),
    ));
    steps.extend(underlay_fence(&pending));
    steps.extend(session_fence(&pending));
    let api = Api::new(steps);
    let outcome = recover_with(&api, &journal, true).await.unwrap();
    api.done();
    closed(&outcome, &pending);
    assert_eq!(
        outcome.evidence.as_ref().unwrap().underlay,
        Some(terminal_underlay)
    );
    assert_eq!(
        outcome.evidence.as_ref().unwrap().session,
        Some(terminal_session)
    );
    assert!(journal.pending().await.unwrap().is_none());
    drop(journal);
    let journal = fixture.open();
    let no_calls = Api::new(vec![]);
    let saved_outcome = recover_with(&no_calls, &journal, false).await.unwrap();
    no_calls.done();
    closed(&saved_outcome, &pending);
}

#[tokio::test]
async fn lost_underlay_retire_reply_recovers_same_operation_from_watermark_after_restart() {
    let fixture = Fixture::new();
    let journal = fixture.open();
    let pending = bound(&journal).await;
    let mut first = observations(&pending, None, 0, Ok(None));
    first.push(Step(
        Call::RetireUnderlay(retirement(&pending)),
        Reply::Unit(Err(RpcError::Unavailable)),
    ));
    let first = Api::new(first);
    assert_eq!(
        recover_with(&first, &journal, true).await.unwrap_err(),
        RecoveryError::UnderlayRetirementPending
    );
    first.done();
    let unresolved = journal.pending().await.unwrap().unwrap();
    assert!(unresolved.recovery.disable_requested);
    assert!(unresolved.recovery.underlay_retired_through.is_none());
    drop(journal);
    let journal = fixture.open();
    let mut next = observations(&pending, None, pending.operation.sequence, Ok(None));
    next.extend(session_fence(&pending));
    let next = Api::new(next);
    let outcome = recover_with(&next, &journal, true).await.unwrap();
    next.done();
    closed(&outcome, &pending);
}

#[tokio::test]
async fn lost_session_retire_reply_recovers_authenticated_barriers_without_new_mutation() {
    let fixture = Fixture::new();
    let journal = fixture.open();
    let pending = bound(&journal).await;
    let mut first = observations(&pending, None, 0, Ok(None));
    first.extend(underlay_fence(&pending));
    first.push(Step(
        Call::RetireSession(pending.operation.clone()),
        Reply::Unit(Err(RpcError::Unavailable)),
    ));
    let first = Api::new(first);
    assert_eq!(
        recover_with(&first, &journal, true).await.unwrap_err(),
        RecoveryError::SessionRetirementPending
    );
    first.done();
    let saved = journal.pending().await.unwrap().unwrap();
    assert!(saved.recovery.session_retire_requested);
    assert!(saved.recovery.session_retired.is_none());
    drop(journal);
    let journal = fixture.open();
    let next = Api::new(observations(
        &pending,
        None,
        pending.operation.sequence,
        Err(RpcError::SessionRetired),
    ));
    let outcome = recover_with(&next, &journal, false).await.unwrap();
    next.done();
    next.read_only();
    closed(&outcome, &pending);
    assert_eq!(
        outcome.evidence.unwrap().session_retired,
        Some(SessionRetirementEvidence::ObservedBarrier)
    );
}

#[tokio::test]
async fn successful_retire_responses_without_matching_barriers_never_clear_pending() {
    for session_stage in [false, true] {
        let fixture = Fixture::new();
        let journal = fixture.open();
        let pending = bound(&journal).await;
        let mut steps = observations(&pending, None, 0, Ok(None));
        if session_stage {
            steps.extend(underlay_fence(&pending));
            steps.push(Step(
                Call::RetireSession(pending.operation.clone()),
                Reply::Unit(Ok(())),
            ));
            steps.push(Step(
                Call::Session(pending.operation.clone()),
                Reply::Session(Ok(None)),
            ));
        } else {
            steps.push(Step(
                Call::RetireUnderlay(retirement(&pending)),
                Reply::Unit(Ok(())),
            ));
            steps.push(Step(
                Call::Watermark(watermark(&pending)),
                Reply::Watermark(Ok(0)),
            ));
        }
        let api = Api::new(steps);
        assert_eq!(
            recover_with(&api, &journal, true).await.unwrap_err(),
            if session_stage {
                RecoveryError::SessionRetirementPending
            } else {
                RecoveryError::UnderlayRetirementPending
            }
        );
        api.done();
        let saved = journal.pending().await.unwrap().unwrap();
        assert_eq!(saved.operation, pending.operation);
        assert!(saved.recovery.session_retired.is_none());
        assert!(journal.latest_retirement().await.unwrap().is_none());
    }
}

#[tokio::test]
async fn mismatched_underlay_or_session_stops_before_any_cleanup_mutation() {
    for bad_underlay in [true, false] {
        let fixture = Fixture::new();
        let journal = fixture.open();
        let pending = bound(&journal).await;
        let before = fixture.state();
        let mut status = underlay(&pending, UnderlayPhase::Ready);
        let mut record = session(&pending, SessionStatus::Open);
        let mut steps = vec![Step(
            Call::Identity,
            Reply::Identity(Ok(provider().identity)),
        )];
        if bad_underlay {
            status.binding.peer_id = "f".repeat(64);
            steps.push(Step(
                Call::Underlay(underlay_query(&pending)),
                Reply::Underlay(Ok(Some(status))),
            ));
        } else {
            record.owner_app = "another.owned.fixture".into();
            steps.extend(
                observations(&pending, Some(status), 0, Ok(Some(record)))
                    .into_iter()
                    .skip(1),
            );
        }
        let api = Api::new(steps);
        assert_eq!(
            recover_with(&api, &journal, true).await.unwrap_err(),
            if bad_underlay {
                RecoveryError::UnderlayMismatch
            } else {
                RecoveryError::SessionMismatch
            }
        );
        api.done();
        api.read_only();
        assert_eq!(fixture.state(), before);
        assert_eq!(journal.pending().await.unwrap(), Some(pending));
    }
}

#[tokio::test]
async fn stop_response_for_another_lease_does_not_authorize_closure() {
    let fixture = Fixture::new();
    let journal = fixture.open();
    let pending = bound(&journal).await;
    let live = underlay(&pending, UnderlayPhase::Ready);
    let mut wrong = underlay(&pending, UnderlayPhase::Closed);
    wrong.binding.lease_id = "different-owned-fixture-lease".into();
    let mut steps = observations(
        &pending,
        Some(live.clone()),
        0,
        Ok(Some(session(&pending, SessionStatus::Open))),
    );
    steps.push(Step(
        Call::Stop(live.binding.clone()),
        Reply::Stopped(Ok(wrong)),
    ));
    let api = Api::new(steps);
    assert_eq!(
        recover_with(&api, &journal, true).await.unwrap_err(),
        RecoveryError::UnderlayMismatch
    );
    api.done();
    let saved = journal.pending().await.unwrap().unwrap();
    assert_eq!(saved.recovery.underlay, Some(live));
    assert!(saved.recovery.session_retired.is_none());
}

#[tokio::test]
async fn observed_session_disappearance_cannot_turn_into_unused_admission_hole() {
    let fixture = Fixture::new();
    let journal = fixture.open();
    let pending = bound(&journal).await;
    let first = Api::new(observations(
        &pending,
        None,
        0,
        Ok(Some(session(&pending, SessionStatus::Open))),
    ));
    recover_with(&first, &journal, false).await.unwrap();
    first.done();
    let saved = journal.pending().await.unwrap().unwrap();
    let before = fixture.state();
    let api = Api::new(observations(&pending, None, 0, Ok(None)));
    assert_eq!(
        recover_with(&api, &journal, true).await.unwrap_err(),
        RecoveryError::InconsistentHistory
    );
    api.done();
    api.read_only();
    assert_eq!(journal.pending().await.unwrap(), Some(saved));
    assert_eq!(fixture.state(), before);
}

#[tokio::test]
async fn provider_unavailable_preserves_original_operation_without_mutating() {
    let fixture = Fixture::new();
    let journal = fixture.open();
    let pending = bound(&journal).await;
    let before = fixture.state();
    let api = Api::new(vec![Step(
        Call::Identity,
        Reply::Identity(Err(RpcError::Unavailable)),
    )]);
    assert_eq!(
        recover_with(&api, &journal, true).await.unwrap_err(),
        RecoveryError::ProviderUnavailable
    );
    api.done();
    api.read_only();
    assert_eq!(journal.pending().await.unwrap(), Some(pending));
    assert_eq!(fixture.state(), before);
}
