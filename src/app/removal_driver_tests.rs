// Included in managed_app::tests. These exercise the production driver with a
// scripted transport and real owned temporary journal; no SDK/network/UI runs.

#[derive(Debug)]
enum RemovalDriverStep {
    Account(Result<String, String>),
    Unregister(Result<AppUnregisterOperationRecord, String>),
    Query(Result<Option<AppUnregisterOperationRecord>, String>),
    Cancel(Result<AppUnregisterOperationRecord, String>),
    Retire(Result<(), String>),
}

struct RemovalDriverTransport {
    store: Store,
    expected: Intent,
    script: std::sync::Mutex<std::collections::VecDeque<RemovalDriverStep>>,
    calls: std::sync::Mutex<Vec<&'static str>>,
}
impl RemovalDriverTransport {
    fn new(store: &Store, expected: &Intent, steps: Vec<RemovalDriverStep>) -> Self {
        Self {
            store: store.clone(),
            expected: expected.clone(),
            script: std::sync::Mutex::new(steps.into()),
            calls: std::sync::Mutex::new(Vec::new()),
        }
    }
    fn step(&self, name: &'static str, intent: Option<&Intent>) -> RemovalDriverStep {
        if let Some(intent) = intent {
            assert_eq!(intent.operation_id, self.expected.operation_id);
            assert_eq!(intent.binding, self.expected.binding);
        }
        self.calls.lock().unwrap().push(name);
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected RPC")
    }
    fn assert_calls(&self, expected: &[&str]) {
        assert!(
            self.script.lock().unwrap().is_empty(),
            "unused scripted RPCs"
        );
        assert_eq!(self.calls.lock().unwrap().as_slice(), expected);
    }
}
impl RemovalTransport for RemovalDriverTransport {
    async fn account(&self) -> Result<String, String> {
        match self.step("account", None) {
            RemovalDriverStep::Account(value) => value,
            other => panic!("unexpected account step: {other:?}"),
        }
    }
    async fn unregister(&self, intent: Intent) -> Result<AppUnregisterOperationRecord, String> {
        let durable = self.store.pending().unwrap().unwrap();
        assert_eq!(durable.operation_id, intent.operation_id);
        assert!(
            durable.dispatch_requested,
            "intent must be durable before dispatch"
        );
        match self.step("unregister", Some(&intent)) {
            RemovalDriverStep::Unregister(value) => value,
            other => panic!("unexpected unregister step: {other:?}"),
        }
    }
    async fn query(&self, intent: Intent) -> Result<Option<AppUnregisterOperationRecord>, String> {
        match self.step("query", Some(&intent)) {
            RemovalDriverStep::Query(value) => value,
            other => panic!("unexpected query step: {other:?}"),
        }
    }
    async fn cancel(&self, intent: Intent) -> Result<AppUnregisterOperationRecord, String> {
        match self.step("cancel", Some(&intent)) {
            RemovalDriverStep::Cancel(value) => value,
            other => panic!("unexpected cancel step: {other:?}"),
        }
    }
    async fn retire(&self, intent: Intent) -> Result<(), String> {
        let durable = self.store.pending().unwrap().unwrap();
        assert_eq!(durable.operation_id, intent.operation_id);
        assert!(
            durable.terminal.is_some(),
            "terminal decision precedes retirement"
        );
        assert!(
            durable.retirement_requested,
            "retirement intent precedes RPC"
        );
        match self.step("retire", Some(&intent)) {
            RemovalDriverStep::Retire(value) => value,
            other => panic!("unexpected retire step: {other:?}"),
        }
    }
}

fn removal_driver_fixture() -> (tempfile::TempDir, Store, Removal, Intent) {
    let directory = tempfile::tempdir().unwrap();
    let mut current = context();
    current.config_dir = directory.path().into();
    let binding = AppRegistrationBinding {
        account_public_key: current.account_id.clone(),
        provider_instance: "c".repeat(32),
        app: AppRecord {
            id: "org.example.browser".into(),
            display_name: "Owned browser fixture".into(),
            protocols: vec!["example.sync.v1".into()],
        },
        registration_revision: "fixture-registration:1".into(),
    };
    let store = Store::open(
        current.config_dir.clone(),
        current.account_id.clone(),
        binding.app.id.clone(),
    )
    .unwrap();
    let intent = store.allocate(binding.clone()).unwrap();
    let removal = Removal {
        context: current,
        app_id: binding.app.id.clone(),
        started: true,
        unregistering: true,
        expected: binding,
        intent: Some(intent.clone()),
        recover_only: false,
        job_sequence: 0,
    };
    (directory, store, removal, intent)
}
fn removal_driver_record(
    intent: &Intent,
    outcome: AppUnregisterOutcome,
) -> AppUnregisterOperationRecord {
    AppUnregisterOperationRecord {
        operation_id: intent.operation_id.clone(),
        expected: intent.binding.clone(),
        decision_provider_instance: intent.binding.provider_instance.clone(),
        outcome,
        closure_basis: None,
    }
}
fn removal_driver_account(intent: &Intent) -> RemovalDriverStep {
    RemovalDriverStep::Account(Ok(intent.binding.account_public_key.clone()))
}
fn removal_driver_terminal(
    result: RemovalResult,
    store: &Store,
    expected: &AppUnregisterOperationRecord,
) {
    let RemovalResult::Terminal(receipt) = result else {
        panic!("expected durable terminal receipt");
    };
    assert_eq!(receipt.intent.terminal.as_ref(), Some(expected));
    assert!(receipt.intent.retirement_requested);
    assert!(matches!(
        receipt.retirement,
        RetirementEvidence::Acknowledged
    ));
    assert!(store.pending().unwrap().is_none());
    assert_eq!(store.last_terminal().unwrap(), Some(receipt));
}

#[tokio::test]
async fn removal_driver_lost_unregister_reopens_journal_and_queries_same_operation() {
    let (_directory, store, removal, intent) = removal_driver_fixture();
    let transport = RemovalDriverTransport::new(
        &store,
        &intent,
        vec![
            removal_driver_account(&intent),
            RemovalDriverStep::Unregister(Err("original reply lost".into())),
        ],
    );
    let error = drive_removal(&removal, store.clone(), true, &transport)
        .await
        .unwrap_err();
    assert!(error.contains("original reply lost"));
    transport.assert_calls(&["account", "unregister"]);
    let saved = store.pending().unwrap().unwrap();
    assert_eq!(saved.operation_id, intent.operation_id);
    assert!(saved.dispatch_requested && saved.terminal.is_none());
    drop(transport);
    drop(store);
    let store = Store::open(
        removal.context.config_dir.clone(),
        removal.context.account_id.clone(),
        removal.app_id.clone(),
    )
    .unwrap();
    assert_eq!(store.pending().unwrap(), Some(saved));
    let applied = removal_driver_record(&intent, AppUnregisterOutcome::Applied);
    let recovered = RemovalDriverTransport::new(
        &store,
        &intent,
        vec![
            removal_driver_account(&intent),
            RemovalDriverStep::Query(Ok(Some(applied.clone()))),
            RemovalDriverStep::Retire(Ok(())),
        ],
    );
    // An accidentally repeated fresh hint cannot repeat an already durable dispatch.
    let result = drive_removal(&removal, store.clone(), true, &recovered)
        .await
        .unwrap();
    recovered.assert_calls(&["account", "query", "retire"]);
    removal_driver_terminal(result, &store, &applied);
}

#[tokio::test]
async fn removal_driver_missing_query_cancels_exact_operation_without_new_unregister() {
    let (_directory, store, removal, intent) = removal_driver_fixture();
    store.mark_dispatch_requested(&intent.operation_id).unwrap();
    let cancelled = removal_driver_record(&intent, AppUnregisterOutcome::Cancelled);
    let transport = RemovalDriverTransport::new(
        &store,
        &intent,
        vec![
            removal_driver_account(&intent),
            RemovalDriverStep::Query(Ok(None)),
            RemovalDriverStep::Cancel(Ok(cancelled.clone())),
            RemovalDriverStep::Retire(Ok(())),
        ],
    );
    let result = drive_removal(&removal, store.clone(), true, &transport)
        .await
        .unwrap();
    transport.assert_calls(&["account", "query", "cancel", "retire"]);
    removal_driver_terminal(result, &store, &cancelled);
}

#[tokio::test]
async fn removal_driver_replacement_cancellation_requires_original_provider_join_basis() {
    let (_directory, store, mut removal, intent) = removal_driver_fixture();
    store.mark_dispatch_requested(&intent.operation_id).unwrap();
    removal.context.generation += 1;
    removal.recover_only = true;
    let mut cancelled = removal_driver_record(&intent, AppUnregisterOutcome::Cancelled);
    cancelled.decision_provider_instance = "d".repeat(32);
    let transport = RemovalDriverTransport::new(
        &store,
        &intent,
        vec![
            removal_driver_account(&intent),
            RemovalDriverStep::Query(Ok(Some(cancelled.clone()))),
        ],
    );
    assert!(
        drive_removal(&removal, store.clone(), false, &transport)
            .await
            .is_err()
    );
    transport.assert_calls(&["account", "query"]);
    let pending = store.pending().unwrap().unwrap();
    assert_eq!(pending.operation_id, intent.operation_id);
    assert_eq!(pending.terminal, Some(cancelled.clone()));
    assert!(!pending.retirement_requested);
    assert!(store.last_terminal().unwrap().is_none());
    cancelled.closure_basis = Some(AppUnregisterClosureBasis::JoinedOriginalProvider {
        provider_instance: intent.binding.provider_instance.clone(),
        retirement_id: 9,
    });
    let successor = RemovalDriverTransport::new(
        &store,
        &intent,
        vec![
            removal_driver_account(&intent),
            RemovalDriverStep::Query(Ok(Some(cancelled.clone()))),
            RemovalDriverStep::Retire(Ok(())),
        ],
    );
    let result = drive_removal(&removal, store.clone(), false, &successor)
        .await
        .unwrap();
    successor.assert_calls(&["account", "query", "retire"]);
    removal_driver_terminal(result, &store, &cancelled);
}

#[tokio::test]
async fn removal_driver_mismatched_operation_or_registration_preserves_pending_intent() {
    for wrong_operation in [true, false] {
        let (_directory, store, removal, intent) = removal_driver_fixture();
        store.mark_dispatch_requested(&intent.operation_id).unwrap();
        let retained = store.pending().unwrap();
        let mut wrong = removal_driver_record(&intent, AppUnregisterOutcome::Applied);
        if wrong_operation {
            wrong.operation_id.sequence += 1;
        } else {
            wrong.expected.registration_revision = "different-registration".into();
        }
        let transport = RemovalDriverTransport::new(
            &store,
            &intent,
            vec![
                removal_driver_account(&intent),
                RemovalDriverStep::Query(Ok(Some(wrong))),
            ],
        );
        assert!(
            drive_removal(&removal, store.clone(), true, &transport)
                .await
                .is_err()
        );
        transport.assert_calls(&["account", "query"]);
        assert_eq!(store.pending().unwrap(), retained);
        assert!(store.last_terminal().unwrap().is_none());
    }
}

#[tokio::test]
async fn removal_driver_account_mismatch_does_not_dispatch_or_mutate_journal() {
    let (_directory, store, removal, intent) = removal_driver_fixture();
    let transport = RemovalDriverTransport::new(
        &store,
        &intent,
        vec![RemovalDriverStep::Account(Ok("f".repeat(64)))],
    );
    assert!(
        drive_removal(&removal, store.clone(), true, &transport)
            .await
            .is_err()
    );
    transport.assert_calls(&["account"]);
    assert_eq!(store.pending().unwrap(), Some(intent));
    assert!(store.last_terminal().unwrap().is_none());
}

#[tokio::test]
async fn removal_driver_lost_retirement_reply_reuses_durable_terminal_without_delete() {
    let (_directory, store, removal, intent) = removal_driver_fixture();
    let applied = removal_driver_record(&intent, AppUnregisterOutcome::Applied);
    let transport = RemovalDriverTransport::new(
        &store,
        &intent,
        vec![
            removal_driver_account(&intent),
            RemovalDriverStep::Unregister(Ok(applied.clone())),
            RemovalDriverStep::Retire(Err("retirement reply lost".into())),
        ],
    );
    assert!(
        drive_removal(&removal, store.clone(), true, &transport)
            .await
            .is_err()
    );
    transport.assert_calls(&["account", "unregister", "retire"]);
    let retained = store.pending().unwrap().unwrap();
    assert!(retained.retirement_requested);
    assert_eq!(retained.terminal, Some(applied.clone()));
    assert!(store.last_terminal().unwrap().is_none());
    let successor = RemovalDriverTransport::new(
        &store,
        &intent,
        vec![
            removal_driver_account(&intent),
            RemovalDriverStep::Retire(Ok(())),
        ],
    );
    let result = drive_removal(&removal, store.clone(), true, &successor)
        .await
        .unwrap();
    successor.assert_calls(&["account", "retire"]);
    removal_driver_terminal(result, &store, &applied);
}
