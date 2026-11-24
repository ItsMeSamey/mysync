//! Private candidate: real engine/storage + owned local SDK identity fixture.
//! These tests are authored, not run. Include as a child module of lib.rs after
//! the reviewed mode implementation. No OS/peer/network permission is simulated.
use super::*;
use centeral_sdk::protocol::{ConnectionPolicy, Request, Response};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

#[derive(Clone)]
struct IdentityFixture {
    root: PathBuf,
    endpoint: PathBuf,
    account: Arc<Mutex<String>>,
}

struct IdentityHandler {
    account: Arc<Mutex<String>>,
    unexpected: Arc<AtomicUsize>,
}

impl centeral_sdk::Handler for IdentityHandler {
    async fn handle(&self, _: &str, request: Request) -> Response {
        match request {
            Request::Ping => Response::Pong,
            Request::GetIdentity => Response::Identity {
                public_key: self.account.lock().unwrap().clone(),
                connection_policy: ConnectionPolicy::Open,
            },
            _ => {
                // In these attachment/configuration scenarios, registering a
                // resource, granting access or sending data is never expected.
                self.unexpected.fetch_add(1, Ordering::SeqCst);
                Response::Error {
                    code: "fixture_unexpected".into(),
                    message: "unexpected request in identity-only fixture".into(),
                }
            }
        }
    }
}

async fn with_identity_fixture<F, Fut>(exercise: F)
where
    F: FnOnce(IdentityFixture) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let endpoint = root.join("endpoint.json");
    let account = Arc::new(Mutex::new("ab".repeat(32)));
    let unexpected = Arc::new(AtomicUsize::new(0));
    let server = centeral_sdk::Server::bind(
        &endpoint,
        IdentityHandler {
            account: account.clone(),
            unexpected: unexpected.clone(),
        },
    )
    .await
    .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let mut server_task = tokio::spawn(server.run_until(async move {
        let _ = stopped.await;
    }));
    let mut exercise_task = tokio::spawn(exercise(IdentityFixture {
        root,
        endpoint: endpoint.clone(),
        account,
    }));
    let outcome = tokio::time::timeout(Duration::from_secs(40), &mut exercise_task).await;
    if outcome.is_err() {
        exercise_task.abort();
        let _ = exercise_task.await;
    }
    let _ = stop.send(());
    let shutdown = tokio::time::timeout(Duration::from_secs(5), &mut server_task).await;
    if shutdown.is_err() {
        server_task.abort();
        let _ = server_task.await;
    }
    // Always join the owned Provider before reporting an assertion/panic from
    // the exercise. Forced fallback is preserved as failure, never a pass.
    outcome
        .expect("mode exercise timed out")
        .expect("mode exercise failed");
    shutdown
        .expect("owned identity fixture did not close normally")
        .expect("identity fixture panicked")
        .expect("identity fixture failed");
    assert!(!endpoint.exists());
    assert_eq!(
        unexpected.load(Ordering::SeqCst),
        0,
        "mode-only operations made a resource/data/grant request"
    );
}

/// Model a real older saved attachment: no mode/creation-pending fields, known
/// account, legacy vector. This avoids assuming the new-create mode defaults.
fn legacy_engine(fixture: &IdentityFixture, suffix: &str) -> (SyncEngine, SyncSet, PathBuf) {
    let config = fixture.root.join(format!("config-{suffix}"));
    let folder = fixture.root.join(format!("folder-{suffix}"));
    let engine = SyncEngine::open_with_endpoint(config.clone(), fixture.endpoint.clone()).unwrap();
    std::fs::create_dir(&folder).unwrap();
    // Construct the actual older wire shape directly. Calling the new add_set
    // API would also create a private offline-intent journal, which a genuine
    // historical attachment does not possess.
    let value = serde_json::json!({
        "id": "11".repeat(16),
        "name": "Legacy attachment",
        "local_root": folder,
        "account_id": fixture.account.lock().unwrap().clone(),
        "group_ids": [],
        "enabled": true,
        "last_sync_ms": null,
        "preserved_copies": []
    });
    let saved = serde_json::json!({"device_id": engine.config.device_id, "sets": [value]});
    std::fs::write(
        config.join("config.json"),
        serde_json::to_vec_pretty(&saved).unwrap(),
    )
    .unwrap();
    drop(engine);
    let engine = SyncEngine::open_with_endpoint(config.clone(), fixture.endpoint.clone()).unwrap();
    let set = engine.sets()[0].clone();
    assert_eq!(set.mode, SyncMode::SendReceive);
    (engine, set, config)
}

#[tokio::test]
async fn mode_change_revalidates_account_exact_snapshot_and_root_without_rewriting_on_failure() {
    with_identity_fixture(|fixture| async move {
        for changed in [
            "account",
            "name",
            "root",
            "groups",
            "enabled",
            "last_sync",
            "preserved",
        ] {
            let (mut stale, expected, config) = legacy_engine(&fixture, changed);
            std::fs::write(expected.local_root.join("keep.txt"), b"owned bytes").unwrap();
            let mut current =
                SyncEngine::open_with_endpoint(config.clone(), fixture.endpoint.clone()).unwrap();
            match changed {
                "account" => *fixture.account.lock().unwrap() = "cd".repeat(32),
                "name" => current.config.sets[0].name = "Other client renamed".into(),
                "root" => {
                    let replacement = fixture.root.join("replacement-root");
                    std::fs::create_dir(&replacement).unwrap();
                    std::fs::write(replacement.join("sentinel"), b"replacement bytes").unwrap();
                    current.config.sets[0].local_root = replacement;
                }
                "groups" => current.config.sets[0].group_ids = vec!["another-group".into()],
                "enabled" => current.config.sets[0].enabled = false,
                "last_sync" => current.config.sets[0].last_sync_ms = Some(17),
                "preserved" => current.config.sets[0]
                    .preserved_copies
                    .push(".centeralsync-preserved-existing/keep.txt".into()),
                _ => unreachable!(),
            }
            if changed != "account" {
                current.persist_config().unwrap();
            }
            let before = std::fs::read(config.join("config.json")).unwrap();
            let error = stale
                .set_mode_expected(&expected, SyncMode::ReceiveOnly)
                .await
                .unwrap_err();
            if changed == "account" {
                assert!(matches!(error, Error::AccountMismatch { ref expected, ref actual }
                    if expected == &"ab".repeat(32) && actual == &"cd".repeat(32)), "wrong account failure: {error}");
            } else {
                assert!(matches!(error, Error::Centeral(ref message)
                    if message == "This folder changed. Refresh and review it before changing sync mode."), "{changed}: wrong rejection: {error}");
            }
            assert_eq!(std::fs::read(config.join("config.json")).unwrap(), before);
            assert_eq!(
                std::fs::read(expected.local_root.join("keep.txt")).unwrap(),
                b"owned bytes"
            );
            *fixture.account.lock().unwrap() = "ab".repeat(32);
        }
        // An unavailable/replaced directory is rejected even with an otherwise
        // current serialized attachment. No new directory is silently created.
        let (mut engine, expected, config) = legacy_engine(&fixture, "missing-root");
        std::fs::remove_dir(&expected.local_root).unwrap();
        let before = std::fs::read(config.join("config.json")).unwrap();
        assert!(matches!(
            engine.set_mode_expected(&expected, SyncMode::SendOnly).await,
            Err(Error::Io(ref error)) if error.kind() == std::io::ErrorKind::NotFound
        ));
        assert!(!expected.local_root.exists());
        assert_eq!(std::fs::read(config.join("config.json")).unwrap(), before);
    })
    .await;
}

#[tokio::test]
async fn queued_sync_snapshot_rejects_a_later_mode_choice_before_provider_data_work() {
    with_identity_fixture(|fixture| async move {
        let (mut queued, old, config) = legacy_engine(&fixture, "queued");
        std::fs::write(old.local_root.join("keep.txt"), b"unchanged local bytes").unwrap();
        let mut chooser = SyncEngine::open_with_endpoint(config.clone(), fixture.endpoint.clone()).unwrap();
        let changed = chooser.set_mode_expected(&old, SyncMode::ReceiveOnly).await.unwrap();
        assert_eq!(changed.mode, SyncMode::ReceiveOnly);
        let saved = std::fs::read(config.join("config.json")).unwrap();
        assert!(matches!(queued.sync_expected(&old).await, Err(Error::Centeral(ref message)) if message.contains("attachment changed")));
        assert_eq!(std::fs::read(config.join("config.json")).unwrap(), saved);
        assert_eq!(std::fs::read(old.local_root.join("keep.txt")).unwrap(), b"unchanged local bytes");
    }).await;
}

#[tokio::test]
async fn pending_recase_or_applied_intent_blocks_mode_change_and_retains_exact_receipts() {
    with_identity_fixture(|fixture| async move {
        for kind in ["recase", "applied"] {
            let (mut engine, expected, config) = legacy_engine(&fixture, kind);
            std::fs::create_dir(expected.local_root.join("Docs")).unwrap();
            std::fs::write(expected.local_root.join("Docs/note.txt"), b"original bytes").unwrap();
            let root = storage::directory(&expected.local_root, false).unwrap();
            let state = engine.state_dir().unwrap();
            let baseline = scan_directory(&root, &engine.config.device_id).unwrap();
            engine.save_manifest(&expected.id, &baseline).unwrap();
            let receipt = if kind == "recase" {
                let name = format!("recase-{}.json", expected.id);
                recase::Journal::begin(&root, &state, &name, "Docs".into(), "docs".into()).unwrap();
                name
            } else {
                let original = baseline.entries.get("Docs/note.txt").unwrap();
                let mut deletion = original.clone();
                deletion.deleted = true;
                deletion.content_hash.clear();
                deletion.size = 0;
                deletion.chunks = 0;
                deletion.object_key = None;
                deletion.modified_ms += 1;
                let mut progress =
                    applied::Progress::open(&state, &expected.id, &root, &baseline).unwrap();
                progress
                    .begin(
                        &root,
                        "Docs/note.txt",
                        "Docs/note.txt",
                        Some(original),
                        &deletion,
                        None,
                    )
                    .unwrap();
                drop(progress);
                assert!(applied::has_pending(&state, &expected.id).unwrap());
                format!("applied-{}.json", expected.id)
            };
            let receipt_before = state.read(&receipt).unwrap();
            let manifest_name = format!("{}.json", expected.id);
            let baseline_before = state.read(&manifest_name).unwrap();
            let config_before = std::fs::read(config.join("config.json")).unwrap();
            let error = engine
                .set_mode_expected(&expected, SyncMode::SendOnly)
                .await
                .unwrap_err();
            assert!(matches!(error, Error::Centeral(ref message)
                if message == "Finish pending folder recovery before changing sync mode. All recovery data has been kept."),
                "{kind}: wrong recovery rejection: {error}");
            assert_eq!(state.read(&receipt).unwrap(), receipt_before);
            assert_eq!(state.read(&manifest_name).unwrap(), baseline_before);
            assert_eq!(
                std::fs::read(config.join("config.json")).unwrap(),
                config_before
            );
            assert_eq!(
                std::fs::read(expected.local_root.join("Docs/note.txt")).unwrap(),
                b"original bytes"
            );
            let spellings = std::fs::read_dir(&expected.local_root)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            assert!(spellings.contains(&std::ffi::OsString::from("Docs")));
            assert!(!spellings.contains(&std::ffi::OsString::from("docs")));
        }
    })
    .await;
}

#[tokio::test]
async fn nondefault_choice_upgrades_once_and_legacy_reader_cannot_silently_ignore_modes() {
    #[derive(Deserialize)]
    struct LegacyConfig {
        #[serde(rename = "device_id")]
        _device_id: String,
        #[serde(rename = "sets")]
        _sets: Vec<serde_json::Value>,
    }
    with_identity_fixture(|fixture| async move {
        let (mut engine, initial, config) = legacy_engine(&fixture, "sticky");
        let legacy = std::fs::read(config.join("config.json")).unwrap();
        let legacy_value: serde_json::Value = serde_json::from_slice(&legacy).unwrap();
        assert!(legacy_value["sets"].is_array());
        assert!(serde_json::from_slice::<LegacyConfig>(&legacy).is_ok());
        let reopened = SyncEngine::open(config.clone()).unwrap();
        assert_eq!(
            std::fs::read(config.join("config.json")).unwrap(),
            legacy,
            "opening legacy data rewrote it without an explicit mode choice"
        );
        drop(reopened);
        let unchanged = engine
            .set_mode_expected(&initial, SyncMode::SendReceive)
            .await
            .unwrap();
        assert_eq!(unchanged, initial);
        let still_legacy: serde_json::Value =
            serde_json::from_slice(&std::fs::read(config.join("config.json")).unwrap()).unwrap();
        assert!(
            still_legacy["sets"].is_array(),
            "an explicit default choice must not activate the mode-only compatibility barrier"
        );
        let read_only = engine
            .set_mode_expected(&initial, SyncMode::ReceiveOnly)
            .await
            .unwrap();
        let upgraded = std::fs::read(config.join("config.json")).unwrap();
        let upgraded_value: serde_json::Value = serde_json::from_slice(&upgraded).unwrap();
        assert_eq!(upgraded_value["sets"]["version"], 2);
        assert_eq!(upgraded_value["sets"]["items"][0]["mode"], "receive_only");
        assert!(serde_json::from_slice::<LegacyConfig>(&upgraded).is_err());
        drop(engine);
        let mut reopened =
            SyncEngine::open_with_endpoint(config.clone(), fixture.endpoint.clone()).unwrap();
        assert_eq!(reopened.sets()[0], read_only);
        let full = reopened
            .set_mode_expected(&read_only, SyncMode::SendReceive)
            .await
            .unwrap();
        assert_eq!(full.mode, SyncMode::SendReceive);
        let still_versioned = std::fs::read(config.join("config.json")).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&still_versioned).unwrap();
        assert_eq!(
            value["sets"]["version"], 2,
            "switching back downgraded the compatibility barrier"
        );
        assert!(serde_json::from_slice::<LegacyConfig>(&still_versioned).is_err());
        drop(reopened);
        assert_eq!(
            SyncEngine::open(config.clone()).unwrap().sets()[0].mode,
            SyncMode::SendReceive
        );
        assert_eq!(
            std::fs::read(config.join("config.json")).unwrap(),
            still_versioned
        );
    })
    .await;
}

#[test]
fn invalid_mode_or_version_is_rejected_without_rewriting_saved_configuration() {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config");
    let mut engine = SyncEngine::open(config.clone()).unwrap();
    let set = engine
        .add_set("Owned folder", directory.path().join("folder"), vec![])
        .unwrap();
    let device_id = engine.config.device_id.clone();
    drop(engine);
    let mut set_value = serde_json::to_value(&set).unwrap();
    set_value.as_object_mut().unwrap().remove("mode");
    assert_eq!(
        serde_json::from_value::<SyncSet>(set_value.clone())
            .unwrap()
            .mode,
        SyncMode::SendReceive
    );
    for mode in ["send_only", "receive_only"] {
        let mut directional = set_value.clone();
        directional["mode"] = serde_json::json!(mode);
        let bytes = serde_json::to_vec(&serde_json::json!({
            "device_id": device_id, "sets": [directional]
        }))
        .unwrap();
        std::fs::write(config.join("config.json"), &bytes).unwrap();
        let error = match SyncEngine::open(config.clone()) {
            Ok(_) => panic!("legacy vector accepted directional mode {mode}"),
            Err(error) => error,
        };
        assert!(matches!(error, Error::State(ref error)
            if error.to_string().contains("directional modes require the versioned attachment store")));
        assert_eq!(std::fs::read(config.join("config.json")).unwrap(), bytes);
    }
    for mode in [
        serde_json::Value::Null,
        serde_json::json!("future_mode"),
        serde_json::json!(7),
    ] {
        let mut invalid = set_value.clone();
        invalid["mode"] = mode;
        let bytes = serde_json::to_vec(&serde_json::json!({"device_id": device_id, "sets": {"version": 2, "items": [invalid]}})).unwrap();
        std::fs::write(config.join("config.json"), &bytes).unwrap();
        assert!(SyncEngine::open(config.clone()).is_err());
        assert_eq!(std::fs::read(config.join("config.json")).unwrap(), bytes);
    }
    for version in [0_u32, 1, 3, u32::MAX] {
        let bytes = serde_json::to_vec(&serde_json::json!({"device_id": device_id, "sets": {"version": version, "items": [set_value]}})).unwrap();
        std::fs::write(config.join("config.json"), &bytes).unwrap();
        assert!(
            SyncEngine::open(config.clone()).is_err(),
            "unknown envelope version {version} accepted"
        );
        assert_eq!(std::fs::read(config.join("config.json")).unwrap(), bytes);
    }
}

#[tokio::test]
async fn mode_review_rejects_another_pinned_provider_even_with_the_same_account() {
    with_identity_fixture(|owner| async move {
        with_identity_fixture(|replacement| async move {
            assert_eq!(
                *owner.account.lock().unwrap(),
                *replacement.account.lock().unwrap(),
                "the fixture must exercise identical accounts on distinct Providers"
            );
            let (mut engine, expected, config) = legacy_engine(&owner, "provider-binding");
            std::fs::write(expected.local_root.join("keep.txt"), b"owned root must stay unchanged").unwrap();
            let config_before = std::fs::read(config.join("config.json")).unwrap();
            let owner_client = Client::connect_to(APP_ID, &owner.endpoint).await.unwrap();
            let reviewed_owner = owner_client.pin_provider_generation().await.unwrap();
            let replacement_client = Client::connect_to(APP_ID, &replacement.endpoint).await.unwrap();
            let reviewed_replacement = replacement_client.pin_provider_generation().await.unwrap();
            assert!(!reviewed_owner.shares_pinned_provider_generation(&reviewed_replacement));

            let error = engine
                .set_mode_expected_with_provider(&expected, SyncMode::ReceiveOnly, &reviewed_replacement)
                .await
                .unwrap_err();
            assert!(matches!(error, Error::Centeral(ref message)
                if message == "The Provider changed. Review this folder's mode again before applying it."),
                "wrong Provider rejection: {error}");
            assert_eq!(std::fs::read(config.join("config.json")).unwrap(), config_before);
            assert_eq!(engine.sets(), std::slice::from_ref(&expected));
            assert_eq!(std::fs::read(expected.local_root.join("keep.txt")).unwrap(), b"owned root must stay unchanged");

            let changed = engine
                .set_mode_expected_with_provider(&expected, SyncMode::ReceiveOnly, &reviewed_owner)
                .await
                .unwrap();
            let mut wanted = expected.clone();
            wanted.mode = SyncMode::ReceiveOnly;
            assert_eq!(changed, wanted);
            drop(engine);
            let reopened = SyncEngine::open_with_endpoint(config, owner.endpoint.clone()).unwrap();
            assert_eq!(reopened.sets(), &[wanted]);
            assert_eq!(std::fs::read(expected.local_root.join("keep.txt")).unwrap(), b"owned root must stay unchanged");
            // Both wrappers stop and join their real SDK servers before returning.
            // Their request counters reject resource/data/grant activity.
        }).await;
    }).await;
}
