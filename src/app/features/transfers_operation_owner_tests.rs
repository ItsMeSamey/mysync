//! Actual Engine owner tests. Every connection future is injected; no SDK RPC is run.
use super::*;
use std::sync::atomic::AtomicUsize;

struct OwnerFixture {
    base: PathBuf,
    context: Context,
    root: PathBuf,
}
impl OwnerFixture {
    fn new() -> Self {
        let base = std::env::temp_dir().join(format!(
            "centeral-operation-owner-{}-{}",
            std::process::id(),
            hex::encode(rand::random::<[u8; 16]>())
        ));
        std::fs::create_dir(&base).expect("exclusive fixture directory");
        let context = Context {
            account_id: "a".repeat(64),
            generation: 7,
            endpoint: centeral_sdk::Endpoint {
                port: 0,
                token: "unused-owned-test-token".into(),
            },
            config_dir: base.clone(),
        };
        let root = base.join("file-transfers").join(&context.account_id);
        std::fs::create_dir_all(&root).expect("create synthetic history root");
        Self {
            base,
            context,
            root,
        }
    }
    fn scope(&self) -> Scope {
        Scope {
            account_id: self.context.account_id.clone(),
            device_id: "b".repeat(64),
            endpoint_marker: "c".repeat(64),
        }
    }
    async fn seed_pending(&self) -> operation_journal::Intent {
        let journal = Journal::open(self.root.clone(), self.scope())
            .await
            .unwrap();
        let offer = TransferOffer {
            id: "1".repeat(32),
            file_name: "owned-fixture.txt".into(),
            size: 4,
            sha256: "d".repeat(64),
        };
        journal
            .begin(
                offer.id.clone(),
                Target::AccountDevice {
                    public_key: "e".repeat(64),
                    device_id: "f".repeat(64),
                },
                offer.metadata().unwrap(),
                self.scope(),
            )
            .await
            .unwrap()
    }
    fn malformed_journal(&self) -> PathBuf {
        let directory = self.root.join("operations");
        std::fs::create_dir(&directory).unwrap();
        let file = directory.join("state.json");
        std::fs::write(&file, b"{preserved malformed journal").unwrap();
        file
    }
}
impl Drop for OwnerFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}
async fn unavailable(polls: Arc<AtomicUsize>) -> Result<Client, String> {
    polls.fetch_add(1, Ordering::SeqCst);
    Err("injected Provider unavailable; no network attempted".into())
}
async fn assert_lock_held(root: PathBuf) {
    let result = tokio::task::spawn_blocking(move || open_history(root))
        .await
        .unwrap();
    assert!(
        result.is_err(),
        "recovery owner must retain the actual history lock"
    );
}
async fn assert_lock_released(root: PathBuf) {
    let (expected, lock) = tokio::task::spawn_blocking(move || open_history(root))
        .await
        .unwrap()
        .unwrap();
    assert!(expected.is_dir());
    drop(lock);
}

#[tokio::test]
async fn pending_operation_and_unavailable_provider_retain_actual_engine_and_lock() {
    let fixture = OwnerFixture::new();
    let intent = fixture.seed_pending().await;
    let path = fixture.root.join("operations/state.json");
    let original = std::fs::read(&path).unwrap();
    let polls = Arc::new(AtomicUsize::new(0));
    let engine = Engine::connect_with(fixture.context.clone(), unavailable(polls.clone()))
        .await
        .unwrap();
    assert_eq!(polls.load(Ordering::SeqCst), 1);
    let snapshot = engine.snapshot();
    assert!(snapshot.recovery_required);
    assert!(!snapshot.recipients_loading);
    assert!(snapshot.recipients.is_empty());
    assert!(
        snapshot
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("injected Provider unavailable")
    );
    assert!(engine.0.journal_required);
    assert!(engine.0.join.lock().await.is_none());
    assert_lock_held(fixture.root.clone()).await;
    let journal = engine
        .0
        .journal
        .lock()
        .await
        .clone()
        .expect("pending journal stays owned");
    assert_eq!(journal.pending().await.unwrap(), vec![intent.clone()]);
    drop(journal);
    let command = Command::Send {
        path: fixture.base.join("must-not-be-read"),
        recipient: Recipient {
            name: "Synthetic peer".into(),
            target: intent.target.clone(),
        },
    };
    assert!(engine.command(command).await.is_err());
    assert!(
        engine
            .command(Command::Resume(intent.transfer_id.clone()))
            .await
            .is_err()
    );
    assert!(engine.command(Command::Refresh).await.is_err());
    assert_eq!(std::fs::read(&path).unwrap(), original);
    let shutdown_polls = Arc::new(AtomicUsize::new(0));
    assert!(
        engine
            .shutdown_with(unavailable(shutdown_polls.clone()))
            .await
            .is_err()
    );
    assert_eq!(shutdown_polls.load(Ordering::SeqCst), 1);
    assert_lock_held(fixture.root.clone()).await;
    assert_eq!(std::fs::read(&path).unwrap(), original);
    let last_owner = engine.clone();
    drop(engine);
    assert_lock_held(fixture.root.clone()).await;
    drop(last_owner);
    assert_lock_released(fixture.root.clone()).await;
    let restored = Journal::recover(fixture.root.clone(), fixture.context.account_id.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored.pending().await.unwrap(), vec![intent]);
}

#[tokio::test]
async fn malformed_journal_retains_owner_and_shutdown_never_polls_provider() {
    let fixture = OwnerFixture::new();
    let path = fixture.malformed_journal();
    let original = std::fs::read(&path).unwrap();
    let polls = Arc::new(AtomicUsize::new(0));
    let engine = Engine::connect_with(fixture.context.clone(), unavailable(polls.clone()))
        .await
        .unwrap();
    assert_eq!(
        polls.load(Ordering::SeqCst),
        0,
        "storage recovery precedes connection"
    );
    assert!(engine.snapshot().recovery_required);
    assert!(engine.0.journal_required);
    assert!(engine.0.journal.lock().await.is_none());
    assert!(engine.0.residual.lock().await.is_empty());
    assert_lock_held(fixture.root.clone()).await;
    let shutdown_polls = Arc::new(AtomicUsize::new(0));
    for _ in 0..2 {
        let error = engine
            .shutdown_with(unavailable(shutdown_polls.clone()))
            .await
            .unwrap_err();
        assert!(error.contains("journal"));
    }
    assert_eq!(shutdown_polls.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_lock_held(fixture.root.clone()).await;
    drop(engine);
    assert_lock_released(fixture.root.clone()).await;
}

#[tokio::test]
async fn disappearance_of_required_unparsed_journal_is_not_successful_cleanup() {
    let fixture = OwnerFixture::new();
    fixture.malformed_journal();
    let polls = Arc::new(AtomicUsize::new(0));
    let engine = Engine::connect_with(fixture.context.clone(), unavailable(polls.clone()))
        .await
        .unwrap();
    assert_eq!(polls.load(Ordering::SeqCst), 0);
    assert!(engine.0.journal_required);
    assert!(engine.0.journal.lock().await.is_none());
    // Remove only this test's intentionally malformed journal to model missing state.
    std::fs::remove_dir_all(fixture.root.join("operations")).unwrap();
    let shutdown_polls = Arc::new(AtomicUsize::new(0));
    let error = engine
        .shutdown_with(unavailable(shutdown_polls.clone()))
        .await
        .unwrap_err();
    assert!(error.contains("missing"));
    assert_eq!(shutdown_polls.load(Ordering::SeqCst), 0);
    assert!(
        !fixture.root.join("operations").exists(),
        "cleanup cannot invent a replacement namespace"
    );
    assert_lock_held(fixture.root.clone()).await;
    drop(engine);
    assert_lock_released(fixture.root.clone()).await;
}

#[tokio::test]
async fn unavailable_provider_without_history_can_close_without_inventing_debt() {
    let fixture = OwnerFixture::new();
    let polls = Arc::new(AtomicUsize::new(0));
    let engine = Engine::connect_with(fixture.context.clone(), unavailable(polls.clone()))
        .await
        .unwrap();
    assert_eq!(polls.load(Ordering::SeqCst), 1);
    assert!(engine.snapshot().recovery_required);
    assert!(!engine.0.journal_required);
    assert!(engine.0.journal.lock().await.is_none());
    assert_lock_held(fixture.root.clone()).await;
    let shutdown_polls = Arc::new(AtomicUsize::new(0));
    engine
        .shutdown_with(unavailable(shutdown_polls.clone()))
        .await
        .unwrap();
    assert_eq!(shutdown_polls.load(Ordering::SeqCst), 0);
    assert!(!fixture.root.join("operations").exists());
    drop(engine);
    assert_lock_released(fixture.root.clone()).await;
}
