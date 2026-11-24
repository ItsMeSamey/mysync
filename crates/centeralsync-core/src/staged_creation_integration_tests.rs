//! Authored private tests: real engine/storage/SDK IPC with an owned in-memory handler.
//! No test/build has been run. This does not qualify real Provider persistence or ACLs.
use super::*;
use centeral_sdk::protocol::{
    AppRecord, ConnectionPolicy, GroupMember, GroupRecord, GroupRole, Request, ResourceAccessGrant,
    ResourceAccessRecord, ResourceKey, ResourceRecord, Response,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const ACCOUNT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const GROUP: &str = "owned-fixture-group";

/// This is the actual pre-mode wire shape: unknown mode/creation fields disappear
/// when an older reader serializes it. It is not a replacement engine implementation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LegacySet {
    id: String,
    name: String,
    local_root: PathBuf,
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    group_ids: Vec<String>,
    #[serde(default = "enabled")]
    enabled: bool,
    #[serde(default)]
    last_sync_ms: Option<u64>,
    #[serde(default)]
    preserved_copies: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct LegacyConfig {
    device_id: String,
    #[serde(default)]
    sets: Vec<LegacySet>,
}

struct ProviderState {
    records: BTreeMap<String, ResourceRecord>,
    registrations: Vec<String>,
    config_path: Option<PathBuf>,
    config_at_registration: Vec<Vec<u8>>,
    commit_then_error_once: bool,
    unexpected: Vec<String>,
    group: GroupRecord,
    group_reads: usize,
    read_only_access: bool,
}
impl Default for ProviderState {
    fn default() -> Self {
        Self {
            records: BTreeMap::new(),
            registrations: Vec::new(),
            config_path: None,
            config_at_registration: Vec::new(),
            commit_then_error_once: false,
            unexpected: Vec::new(),
            group_reads: 0,
            read_only_access: false,
            group: GroupRecord {
                id: GROUP.into(),
                name: "Owned group".into(),
                members: vec![GroupMember {
                    public_key: ACCOUNT.into(),
                    role: GroupRole::Admin,
                }],
                resources: vec![ResourceKey {
                    app_id: "other-app".into(),
                    resource_id: "preserved".into(),
                }],
                created_at: 1,
            },
        }
    }
}
struct CreationHandler(Arc<Mutex<ProviderState>>);
impl centeral_sdk::Handler for CreationHandler {
    async fn handle(&self, app_id: &str, request: Request) -> Response {
        assert_eq!(app_id, APP_ID);
        let mut state = self.0.lock().unwrap();
        match request {
            Request::Ping => Response::Pong,
            Request::GetIdentity => Response::Identity {
                public_key: ACCOUNT.into(),
                connection_policy: ConnectionPolicy::Open,
            },
            Request::RegisterApp(registration) => Response::App(AppRecord {
                id: app_id.into(),
                display_name: registration.display_name,
                protocols: registration.protocols,
            }),
            Request::ListGroups => {
                state.group_reads += 1;
                Response::Groups(vec![state.group.clone()])
            }
            Request::ListResources => {
                Response::Resources(state.records.values().cloned().collect())
            }
            Request::GetResourceAccess {
                resource_id,
                expected_public_key,
            } => {
                let record = state
                    .records
                    .get(&resource_id)
                    .expect("unknown fixture resource");
                assert_eq!(record.public_key, expected_public_key);
                Response::ResourceAccess(ResourceAccessRecord {
                    key: record.key.clone(),
                    public_key: record.public_key.clone(),
                    can_read: true,
                    can_write: !state.read_only_access,
                    grants: if state.read_only_access {
                        vec![ResourceAccessGrant::Group {
                            group_id: GROUP.into(),
                            role: GroupRole::Spectator,
                        }]
                    } else {
                        vec![ResourceAccessGrant::LocalOwner { can_write: true }]
                    },
                })
            }
            Request::RegisterResource(registration) => {
                let config =
                    std::fs::read(state.config_path.as_ref().expect("owned config binding"))
                        .unwrap();
                state.config_at_registration.push(config);
                assert!(
                    !state.records.contains_key(&registration.id),
                    "duplicated creation after ambiguous error"
                );
                state.registrations.push(registration.id.clone());
                let record = ResourceRecord {
                    key: ResourceKey {
                        app_id: app_id.into(),
                        resource_id: registration.id.clone(),
                    },
                    display_name: registration.display_name,
                    kind: registration.kind,
                    public_key: format!("{:064x}", state.records.len() + 1),
                    metadata: registration.metadata,
                };
                state.records.insert(registration.id, record.clone());
                if std::mem::take(&mut state.commit_then_error_once) {
                    // A real error response after fixture-side commit, not a claim
                    // that the transport itself dropped a response.
                    Response::Error {
                        code: "fixture_ambiguous_registration".into(),
                        message: "fixture committed the resource before returning this error"
                            .into(),
                    }
                } else {
                    Response::Resource(record)
                }
            }
            other => {
                let operation = serde_json::to_value(&other).unwrap()["operation"]
                    .as_str()
                    .unwrap_or("unknown")
                    .to_owned();
                state.unexpected.push(operation.clone());
                Response::Error {
                    code: "fixture_unexpected".into(),
                    message: format!("setup attempted unexpected {operation}"),
                }
            }
        }
    }
}

#[derive(Clone)]
struct Fixture {
    root: PathBuf,
    endpoint: PathBuf,
    provider: Arc<Mutex<ProviderState>>,
}
impl Fixture {
    fn engine(&self) -> (SyncEngine, PathBuf) {
        let config = self.root.join("config");
        let engine = SyncEngine::open_with_endpoint(config.clone(), self.endpoint.clone()).unwrap();
        self.provider.lock().unwrap().config_path = Some(config.join("config.json"));
        (engine, config)
    }
    fn reopen(&self, config: &std::path::Path) -> SyncEngine {
        SyncEngine::open_with_endpoint(config.to_path_buf(), self.endpoint.clone()).unwrap()
    }
}
async fn with_fixture<F, Fut>(exercise: F)
where
    F: FnOnce(Fixture) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let endpoint = root.join("endpoint.json");
    let provider = Arc::new(Mutex::new(ProviderState::default()));
    let server = centeral_sdk::Server::bind(&endpoint, CreationHandler(provider.clone()))
        .await
        .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let mut server_task = tokio::spawn(server.run_until(async move {
        let _ = stopped.await;
    }));
    let mut task = tokio::spawn(exercise(Fixture {
        root,
        endpoint: endpoint.clone(),
        provider: provider.clone(),
    }));
    let result = tokio::time::timeout(Duration::from_secs(45), &mut task).await;
    if result.is_err() {
        task.abort();
        let _ = task.await;
    }
    let _ = stop.send(());
    let closed = tokio::time::timeout(Duration::from_secs(5), &mut server_task).await;
    if closed.is_err() {
        server_task.abort();
        let _ = server_task.await;
    }
    // Ordinary closure is joined before assertion propagation; timeout fallback
    // is always a test failure, never evidence of clean shutdown.
    result
        .expect("staged creation test timed out")
        .expect("staged creation test panicked");
    closed
        .expect("owned SDK fixture did not stop normally")
        .expect("owned SDK fixture panicked")
        .expect("owned SDK fixture failed");
    assert!(!endpoint.exists());
    assert!(
        provider.lock().unwrap().unexpected.is_empty(),
        "setup issued data or grant writes"
    );
}
fn config_bytes(config: &std::path::Path) -> Vec<u8> {
    std::fs::read(config.join("config.json")).unwrap()
}
fn legacy(bytes: &[u8]) -> LegacyConfig {
    serde_json::from_slice(bytes).expect("default setups must remain readable by legacy Vec schema")
}
fn assert_registration_namespace(provider: &ProviderState, id: &str) {
    assert_eq!(
        provider.registrations,
        [
            files_resource(id),
            manifest_resource(id),
            entries_resource(id)
        ]
    );
}
fn assert_new_id_hidden_during_registration(provider: &ProviderState, id: &str) {
    assert_eq!(provider.config_at_registration.len(), 3);
    for config in &provider.config_at_registration {
        assert!(
            legacy(config).sets.iter().all(|set| set.id != id),
            "unfinished setup was exposed before bundle binding"
        );
    }
}

#[tokio::test]
async fn offline_intent_survives_an_actual_legacy_wire_round_trip_and_confirms_original_id() {
    with_fixture(|fixture| async move {
        let (mut engine, config) = fixture.engine();
        let folder = fixture.root.join("offline-folder");
        let original = engine.add_set("Offline folder", folder, vec![]).unwrap();
        std::fs::write(
            original.local_root.join("keep.txt"),
            b"retained offline bytes",
        )
        .unwrap();
        let before_legacy = config_bytes(&config);
        let old = legacy(&before_legacy);
        let rewritten = serde_json::to_vec_pretty(&old).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&rewritten).unwrap();
        assert!(value["sets"][0].get("mode").is_none());
        assert!(value["sets"][0].get("resource_creation_pending").is_none());
        {
            let _lock = storage::lock(&engine.config_root).unwrap();
            storage::atomic_write(&engine.config_root, "config.json", &rewritten).unwrap();
        }
        drop(engine);
        let mut reopened = fixture.reopen(&config);
        let stripped = reopened.sets()[0].clone();
        assert_eq!(stripped.id, original.id);
        assert!(!stripped.resource_creation_pending);
        let confirmed = reopened.confirm_account(&stripped, ACCOUNT).await.unwrap();
        assert_eq!(confirmed.id, original.id);
        assert_eq!(confirmed.account_id.as_deref(), Some(ACCOUNT));
        assert!(!confirmed.resource_creation_pending);
        assert_eq!(
            std::fs::read(original.local_root.join("keep.txt")).unwrap(),
            b"retained offline bytes"
        );
        assert!(reopened.pending_creations().unwrap().is_empty());
        assert_eq!(legacy(&config_bytes(&config)).sets.len(), 1);
        let provider = fixture.provider.lock().unwrap();
        assert_registration_namespace(&provider, &original.id);
        assert_new_id_hidden_during_registration(&provider, &original.id);
    })
    .await;
}

#[tokio::test]
async fn failed_default_creation_preserves_old_config_and_reopens_the_same_hidden_identity() {
    with_fixture(|fixture| async move {
        let (engine, config) = fixture.engine();
        let old_root = fixture.root.join("old-folder");
        std::fs::create_dir(&old_root).unwrap();
        std::fs::write(old_root.join("old.txt"), b"existing folder bytes").unwrap();
        let mut old = legacy(&config_bytes(&config));
        let original_old = LegacySet {
            id: "22".repeat(16),
            name: "Existing legacy folder".into(),
            local_root: old_root.clone(),
            account_id: Some(ACCOUNT.into()),
            group_ids: vec![],
            enabled: true,
            last_sync_ms: Some(17),
            preserved_copies: vec![".centeralsync-preserved-existing/old.txt".into()],
        };
        old.sets.push(original_old.clone());
        {
            let _lock = storage::lock(&engine.config_root).unwrap();
            storage::atomic_write(
                &engine.config_root,
                "config.json",
                &serde_json::to_vec_pretty(&old).unwrap(),
            )
            .unwrap();
        }
        drop(engine);
        let mut engine = fixture.reopen(&config);
        let before = config_bytes(&config);
        fixture.provider.lock().unwrap().commit_then_error_once = true;
        let new_root = fixture.root.join("new-folder");
        let error = engine
            .add_set_for_account(ACCOUNT, "New default", new_root.clone(), vec![])
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("fixture committed the resource"),
            "wrong failure: {error}"
        );
        assert_eq!(
            config_bytes(&config),
            before,
            "ordinary Create changed existing shared config before completion"
        );
        assert_eq!(engine.sets().len(), 1);
        let pending = engine.pending_creations().unwrap();
        assert_eq!(pending.len(), 1);
        let pending = pending[0].clone();
        assert!(!pending.restores_unconfirmed_attachment());
        assert!(!pending.ready_for_sharing());
        assert_eq!(pending.set.local_root, new_root);
        let first_key = fixture.provider.lock().unwrap().records[&files_resource(&pending.set.id)]
            .public_key
            .clone();
        drop(engine);
        let mut reopened = fixture.reopen(&config);
        assert_eq!(reopened.pending_creations().unwrap(), vec![pending.clone()]);
        let completed = reopened.retry_creation(&pending).await.unwrap();
        assert_eq!(completed.id, pending.set.id);
        assert!(reopened.pending_creations().unwrap().is_empty());
        let after = legacy(&config_bytes(&config));
        assert_eq!(
            after.sets.iter().find(|set| set.id == original_old.id),
            Some(&original_old)
        );
        assert_eq!(
            std::fs::read(old_root.join("old.txt")).unwrap(),
            b"existing folder bytes"
        );
        let provider = fixture.provider.lock().unwrap();
        assert_eq!(
            provider.records[&files_resource(&completed.id)].public_key,
            first_key
        );
        assert_registration_namespace(&provider, &completed.id);
        assert_new_id_hidden_during_registration(&provider, &completed.id);
    })
    .await;
}

#[tokio::test]
async fn cancelling_failed_confirmation_restores_original_config_and_keeps_created_resources() {
    with_fixture(|fixture| async move {
        let (mut engine, config) = fixture.engine();
        let original = engine
            .add_set("Keep unconfirmed", fixture.root.join("keep-folder"), vec![])
            .unwrap();
        std::fs::write(original.local_root.join("keep.txt"), b"keep after cancel").unwrap();
        let original_config = config_bytes(&config);
        fixture.provider.lock().unwrap().commit_then_error_once = true;
        let error = engine
            .confirm_account(&original, ACCOUNT)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("fixture committed the resource"),
            "wrong failure: {error}"
        );
        assert!(legacy(&config_bytes(&config)).sets.is_empty());
        let pending = engine.pending_creations().unwrap()[0].clone();
        assert!(pending.restores_unconfirmed_attachment());
        assert_eq!(pending.set.id, original.id);
        let created = fixture.provider.lock().unwrap().records.clone();
        assert_eq!(created.len(), 1);
        drop(engine);
        let mut reopened = fixture.reopen(&config);
        let pending = reopened.pending_creations().unwrap()[0].clone();
        reopened.cancel_creation(&pending).await.unwrap();
        assert_eq!(reopened.sets(), std::slice::from_ref(&original));
        assert_eq!(config_bytes(&config), original_config);
        assert!(reopened.pending_creations().unwrap().is_empty());
        assert_eq!(
            std::fs::read(original.local_root.join("keep.txt")).unwrap(),
            b"keep after cancel"
        );
        assert_eq!(fixture.provider.lock().unwrap().records, created);
        // The restored marker still permits a later explicit confirmation of the
        // same identity; cancel did not discard the only new-space intent.
        let confirmed = reopened.confirm_account(&original, ACCOUNT).await.unwrap();
        assert_eq!(confirmed.id, original.id);
        let provider = fixture.provider.lock().unwrap();
        assert_registration_namespace(&provider, &original.id);
    })
    .await;
}

#[tokio::test]
async fn requested_groups_keep_setup_private_until_the_reviewed_grants_are_observed() {
    with_fixture(|fixture| async move {
        let (mut engine, config) = fixture.engine();
        let before = config_bytes(&config);
        let error = engine
            .add_set_for_account(
                ACCOUNT,
                "Grouped folder",
                fixture.root.join("group-folder"),
                vec![GROUP.into()],
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::SharingReviewRequired { ref group_id } if group_id == GROUP),
            "wrong failure: {error}"
        );
        assert_eq!(config_bytes(&config), before);
        let pending = engine.pending_creations().unwrap()[0].clone();
        assert!(pending.ready_for_sharing());
        assert_eq!(pending.set.group_ids, [GROUP]);
        let again = engine.retry_creation(&pending).await.unwrap_err();
        assert!(
            matches!(again, Error::SharingReviewRequired { ref group_id } if group_id == GROUP)
        );
        assert_eq!(config_bytes(&config), before);
        // This fixture supplies already-approved grant state. The atomic grant
        // API and review UI are qualified separately; this test does not emulate
        // their success or permit the background engine to create a grant.
        {
            let mut provider = fixture.provider.lock().unwrap();
            let keys = provider
                .records
                .values()
                .map(|record| record.key.clone())
                .collect::<Vec<_>>();
            provider.group.resources.extend(keys);
        }
        drop(engine);
        let mut reopened = fixture.reopen(&config);
        let current = reopened.pending_creations().unwrap()[0].clone();
        let completed = reopened.retry_creation(&current).await.unwrap();
        assert_eq!(completed.id, pending.set.id);
        assert_eq!(completed.group_ids, [GROUP]);
        let after = legacy(&config_bytes(&config));
        assert_eq!(after.sets.len(), 1);
        assert_eq!(after.sets[0].group_ids, [GROUP]);
        assert!(reopened.pending_creations().unwrap().is_empty());
        let provider = fixture.provider.lock().unwrap();
        assert_registration_namespace(&provider, &completed.id);
        assert_new_id_hidden_during_registration(&provider, &completed.id);
        assert!(
            provider
                .group
                .resources
                .iter()
                .any(|key| key.app_id == "other-app" && key.resource_id == "preserved")
        );
    })
    .await;
}

fn supply_existing_bundle(provider: &mut ProviderState, id: &str) {
    for (index, (resource_id, kind)) in [
        (files_resource(id), ResourceKind::Hyperdrive),
        (manifest_resource(id), ResourceKind::KeyValue),
        (entries_resource(id), ResourceKind::AppendOnlyLog),
    ]
    .into_iter()
    .enumerate()
    {
        let record = ResourceRecord {
            key: ResourceKey {
                app_id: APP_ID.into(),
                resource_id: resource_id.clone(),
            },
            display_name: "Existing shared resource".into(),
            kind,
            public_key: format!("{:064x}", index + 100),
            metadata: BTreeMap::from([
                ("centeralsync.set_id".into(), id.into()),
                ("centeralsync.name".into(), "Existing shared folder".into()),
                ("centeralsync.alpha".into(), "true".into()),
            ]),
        };
        assert!(provider.records.insert(resource_id, record).is_none());
    }
}

#[tokio::test]
async fn attaching_existing_bundle_stays_private_until_requested_sharing_is_present() {
    with_fixture(|fixture| async move {
        let (mut engine, config) = fixture.engine();
        let available = AvailableSet {
            can_write: None,
            id: "33".repeat(16),
            name: "Existing".into(),
            account_id: ACCOUNT.into(),
        };
        supply_existing_bundle(&mut fixture.provider.lock().unwrap(), &available.id);
        let known_resources = fixture.provider.lock().unwrap().records.clone();
        let before = config_bytes(&config);
        let root = fixture.root.join("attached-existing");
        let error = engine
            .attach_set_for_account(&available, "Attached", root.clone(), vec![GROUP.into()])
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::SharingReviewRequired { ref group_id } if group_id == GROUP),
            "wrong failure: {error}"
        );
        assert_eq!(config_bytes(&config), before);
        assert!(engine.sets().is_empty());
        let pending = engine.pending_creations().unwrap()[0].clone();
        assert!(pending.ready_for_sharing());
        assert!(
            !pending.set.resource_creation_pending,
            "an attachment must not acquire creation authority"
        );
        assert!(!pending.creates_new_space());
        assert_eq!(pending.set.id, available.id);
        {
            let mut provider = fixture.provider.lock().unwrap();
            assert!(provider.registrations.is_empty());
            assert_eq!(provider.records, known_resources);
            // Supply already-reviewed grants only; this is a setup-gate test.
            provider
                .group
                .resources
                .extend(known_resources.values().map(|record| record.key.clone()));
        }
        drop(engine);
        let mut reopened = fixture.reopen(&config);
        let current = reopened.pending_creations().unwrap()[0].clone();
        let attached = reopened.retry_creation(&current).await.unwrap();
        assert_eq!(attached.id, available.id);
        assert_eq!(attached.group_ids, [GROUP]);
        assert!(!attached.resource_creation_pending);
        assert!(reopened.pending_creations().unwrap().is_empty());
        assert_eq!(legacy(&config_bytes(&config)).sets.len(), 1);
        let reused = reopened
            .attach_set_for_account(&available, "Ignored replacement", root, vec![])
            .await
            .unwrap();
        assert_eq!(
            reused, attached,
            "active reuse changed the original group intent"
        );
        let provider = fixture.provider.lock().unwrap();
        assert!(provider.registrations.is_empty());
        assert_eq!(provider.records, known_resources);
    })
    .await;
}

#[tokio::test]
async fn receive_only_existing_attachment_never_registers_resources_or_reads_group_grants() {
    with_fixture(|fixture| async move {
        let (engine, config) = fixture.engine();
        let old_root = fixture.root.join("already-active");
        std::fs::create_dir(&old_root).unwrap();
        std::fs::write(old_root.join("keep.txt"), b"existing active bytes").unwrap();
        let old_set = LegacySet {
            id: "44".repeat(16),
            name: "Already active".into(),
            local_root: old_root.clone(),
            account_id: Some(ACCOUNT.into()),
            group_ids: vec![],
            enabled: true,
            last_sync_ms: Some(23),
            preserved_copies: vec![],
        };
        let mut old_config = legacy(&config_bytes(&config));
        old_config.sets.push(old_set);
        {
            let _lock = storage::lock(&engine.config_root).unwrap();
            storage::atomic_write(
                &engine.config_root,
                "config.json",
                &serde_json::to_vec_pretty(&old_config).unwrap(),
            )
            .unwrap();
        }
        drop(engine);
        let mut engine = fixture.reopen(&config);
        let preserved = engine.sets()[0].clone();
        let available = AvailableSet {
            can_write: None,
            id: "55".repeat(16),
            name: "Readable existing".into(),
            account_id: ACCOUNT.into(),
        };
        {
            let mut provider = fixture.provider.lock().unwrap();
            supply_existing_bundle(&mut provider, &available.id);
            provider.read_only_access = true;
        }
        let attached = engine
            .attach_set_for_account_with_mode(
                &available,
                "Read only",
                fixture.root.join("readonly"),
                vec![GROUP.into()],
                SyncMode::ReceiveOnly,
            )
            .await
            .unwrap();
        assert_eq!(attached.mode, SyncMode::ReceiveOnly);
        assert!(!attached.resource_creation_pending);
        assert_eq!(
            engine.sets().iter().find(|set| set.id == preserved.id),
            Some(&preserved)
        );
        assert_eq!(
            std::fs::read(old_root.join("keep.txt")).unwrap(),
            b"existing active bytes"
        );
        assert!(engine.pending_creations().unwrap().is_empty());
        // Explicit directional choice uses the reviewed v2 barrier; this is not
        // a claim that an old binary can read directional configuration.
        let saved: serde_json::Value = serde_json::from_slice(&config_bytes(&config)).unwrap();
        assert_eq!(saved["sets"]["version"], 2);
        let provider = fixture.provider.lock().unwrap();
        assert!(provider.registrations.is_empty());
        assert_eq!(
            provider.group_reads, 0,
            "Receive-only attachment queried grant mutation prerequisites"
        );
        assert_eq!(provider.records.len(), 3);
    })
    .await;
}

#[tokio::test]
async fn confirming_legacy_existing_bundle_keeps_unreviewed_groups_hidden_and_cancel_restores_it() {
    with_fixture(|fixture| async move {
        let (mut engine, config) = fixture.engine();
        let id = "66".repeat(16);
        let original = engine
            .attach_set(
                id.clone(),
                "Legacy existing",
                fixture.root.join("legacy-existing"),
                vec![GROUP.into()],
            )
            .unwrap();
        assert!(original.account_id.is_none());
        assert!(!original.resource_creation_pending);
        assert!(engine.pending_creations().unwrap().is_empty());
        std::fs::write(
            original.local_root.join("keep.txt"),
            b"legacy existing bytes",
        )
        .unwrap();
        supply_existing_bundle(&mut fixture.provider.lock().unwrap(), &id);
        let original_config = config_bytes(&config);
        let original_resources = fixture.provider.lock().unwrap().records.clone();
        let error = engine
            .confirm_account(&original, ACCOUNT)
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::SharingReviewRequired { ref group_id } if group_id == GROUP),
            "wrong legacy confirmation failure: {error}"
        );
        assert!(legacy(&config_bytes(&config)).sets.is_empty());
        let pending = engine.pending_creations().unwrap()[0].clone();
        assert!(pending.ready_for_sharing());
        assert!(pending.restores_unconfirmed_attachment());
        assert!(!pending.creates_new_space());
        assert!(!pending.set.resource_creation_pending);
        assert!(fixture.provider.lock().unwrap().registrations.is_empty());
        drop(engine);
        let mut reopened = fixture.reopen(&config);
        let current = reopened.pending_creations().unwrap()[0].clone();
        reopened.cancel_creation(&current).await.unwrap();
        assert_eq!(reopened.sets(), std::slice::from_ref(&original));
        assert_eq!(config_bytes(&config), original_config);
        assert!(reopened.pending_creations().unwrap().is_empty());
        assert_eq!(fixture.provider.lock().unwrap().records, original_resources);
        let error = reopened
            .confirm_account(&original, ACCOUNT)
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::SharingReviewRequired { ref group_id } if group_id == GROUP)
        );
        let pending = reopened.pending_creations().unwrap()[0].clone();
        {
            let mut provider = fixture.provider.lock().unwrap();
            // The separate sharing-review tests own actual grant mutation checks.
            provider
                .group
                .resources
                .extend(original_resources.values().map(|record| record.key.clone()));
        }
        let confirmed = reopened.retry_creation(&pending).await.unwrap();
        assert_eq!(confirmed.id, id);
        assert_eq!(confirmed.account_id.as_deref(), Some(ACCOUNT));
        assert_eq!(confirmed.group_ids, [GROUP]);
        assert!(!confirmed.resource_creation_pending);
        assert_eq!(
            std::fs::read(original.local_root.join("keep.txt")).unwrap(),
            b"legacy existing bytes"
        );
        assert!(reopened.pending_creations().unwrap().is_empty());
        let provider = fixture.provider.lock().unwrap();
        assert!(provider.registrations.is_empty());
        assert_eq!(provider.records, original_resources);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn published_setup_cleanup_retains_later_legacy_progress_and_blocks_mode_until_retired() {
    with_fixture(|fixture| async move {
        let (mut engine, config) = fixture.engine();
        let root = fixture.root.join("published-folder");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("keep.txt"), b"published folder bytes").unwrap();
        let state = engine.state_dir().unwrap();
        let fault = sync_creation::publication_cleanup_fault::Failure::start(&state).unwrap();
        let error = engine.add_set_for_account(ACCOUNT, "Published", root.clone(), vec![]).await.unwrap_err();
        assert!(matches!(error, Error::Io(ref error)
            if error.to_string() == sync_creation::publication_cleanup_fault::MESSAGE),
            "wrong publication cleanup failure: {error}");
        assert_eq!(fault.hits(), 1);
        drop(fault);

        let saved = legacy(&config_bytes(&config));
        assert_eq!(saved.sets.len(), 1, "publication did not precede the cleanup fault");
        let id = saved.sets[0].id.clone();
        let pending = engine.pending_creations().unwrap()[0].clone();
        assert_eq!(pending.set.id, id);
        assert!(!pending.ready_for_sharing());
        let staged: serde_json::Value = serde_json::from_slice(&state.read("pending-creations.json").unwrap()).unwrap();
        assert_eq!(staged["entries"][0]["phase"], "publishing");
        let registrations = fixture.provider.lock().unwrap().registrations.clone();
        assert_eq!(registrations.len(), 3);
        let resources = fixture.provider.lock().unwrap().records.clone();

        // An ordinary old schema writer changes legitimate mutable progress after
        // the new attachment was published. Supply a real retained backup too.
        let backup = ".centeralsync-preserved-existing/backup.txt";
        std::fs::create_dir(root.join(".centeralsync-preserved-existing")).unwrap();
        std::fs::write(root.join(backup), b"retained backup bytes").unwrap();
        let mut old = saved;
        old.sets[0].enabled = false;
        old.sets[0].last_sync_ms = Some(73);
        old.sets[0].preserved_copies = vec![backup.into()];
        let legacy_bytes = serde_json::to_vec_pretty(&old).unwrap();
        {
            let _lock = storage::lock(&engine.config_root).unwrap();
            storage::atomic_write(&engine.config_root, "config.json", &legacy_bytes).unwrap();
        }
        drop(engine);
        let mut reopened = fixture.reopen(&config);
        let current = reopened.sets()[0].clone();
        assert!(!current.enabled);
        assert_eq!(current.last_sync_ms, Some(73));
        assert_eq!(current.preserved_copies, [backup]);
        let pending = reopened.pending_creations().unwrap()[0].clone();
        let blocked = reopened.set_mode_expected(&current, SyncMode::ReceiveOnly).await.unwrap_err();
        assert!(matches!(blocked, Error::Centeral(ref message)
            if message == "This folder already has a pending setup. Retry or cancel that saved setup before creating another."),
            "wrong pending mode rejection: {blocked}");
        let enabled_error = reopened.set_enabled_expected(&current, true).unwrap_err();
        assert!(matches!(enabled_error, Error::Centeral(ref message)
            if message == "This folder already has a pending setup. Retry or cancel that saved setup before creating another."),
            "wrong pending enabled-state rejection: {enabled_error}");
        assert_eq!(config_bytes(&config), legacy_bytes);

        let reconciled = reopened.retry_creation(&pending).await.unwrap();
        assert_eq!(reconciled, current, "cleanup overwrote an older client's mutable progress");
        assert_eq!(config_bytes(&config), legacy_bytes, "receipt cleanup rewrote shared config");
        assert!(reopened.pending_creations().unwrap().is_empty());
        assert_eq!(fixture.provider.lock().unwrap().registrations, registrations);
        assert_eq!(fixture.provider.lock().unwrap().records, resources);
        assert_eq!(std::fs::read(root.join("keep.txt")).unwrap(), b"published folder bytes");
        assert_eq!(std::fs::read(root.join(backup)).unwrap(), b"retained backup bytes");

        let changed = reopened.set_mode_expected(&current, SyncMode::ReceiveOnly).await.unwrap();
        let mut expected = current;
        expected.mode = SyncMode::ReceiveOnly;
        assert_eq!(changed, expected);
        assert_eq!(std::fs::read(root.join("keep.txt")).unwrap(), b"published folder bytes");
        assert_eq!(std::fs::read(root.join(backup)).unwrap(), b"retained backup bytes");
    }).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn cancelling_prepared_or_restored_setup_preserves_later_legacy_progress() {
    for phase in ["prepared", "cancelling"] {
        with_fixture(move |fixture| async move {
        let (mut engine, config) = fixture.engine();
        let original = engine.add_set("Before hide", fixture.root.join("before-hide"), vec![]).unwrap();
        std::fs::write(original.local_root.join("keep.txt"), b"unconfirmed folder bytes").unwrap();
        let state = engine.state_dir().unwrap();
        let original_config = config_bytes(&config);
        let original_store: serde_json::Value = serde_json::from_slice(&state.read("pending-creations.json").unwrap()).unwrap();
        if phase == "prepared" {
            let fault = storage::directory_sync_fault::Failure::start(&state).unwrap();
            let error = engine.confirm_account(&original, ACCOUNT).await.unwrap_err();
            assert!(matches!(error, Error::Io(ref error)
                if error.to_string() == storage::directory_sync_fault::MESSAGE),
                "wrong Prepared-save failure: {error}");
            assert_eq!(fault.hits(), 1);
            drop(fault);
            // The real Prepared rename precedes this state-directory fsync failure.
            assert!(fixture.provider.lock().unwrap().registrations.is_empty());
            assert!(fixture.provider.lock().unwrap().records.is_empty());
        } else {
            fixture.provider.lock().unwrap().commit_then_error_once = true;
            let error = engine.confirm_account(&original, ACCOUNT).await.unwrap_err();
            assert!(error.to_string().contains("fixture committed the resource"), "wrong setup failure: {error}");
            assert!(legacy(&config_bytes(&config)).sets.is_empty());
            let hidden = engine.pending_creations().unwrap()[0].clone();
            let fault = sync_creation::publication_cleanup_fault::Failure::start(&state).unwrap();
            let error = engine.cancel_creation(&hidden).await.unwrap_err();
            assert!(matches!(error, Error::Io(ref error)
                if error.to_string() == sync_creation::publication_cleanup_fault::MESSAGE),
                "wrong restored-stage cleanup failure: {error}");
            assert_eq!(fault.hits(), 1);
            drop(fault);
            assert_eq!(fixture.provider.lock().unwrap().registrations.len(), 1);
            assert_eq!(fixture.provider.lock().unwrap().records.len(), 1);
        }
        assert_eq!(config_bytes(&config), original_config);
        let prepared: serde_json::Value = serde_json::from_slice(&state.read("pending-creations.json").unwrap()).unwrap();
        assert_eq!(prepared["entries"][0]["phase"], phase);
        assert_eq!(prepared["offline"], original_store["offline"]);
        let registrations = fixture.provider.lock().unwrap().registrations.clone();
        let resources = fixture.provider.lock().unwrap().records.clone();

        let backup = ".centeralsync-preserved-existing/before-hide.txt";
        std::fs::create_dir(original.local_root.join(".centeralsync-preserved-existing")).unwrap();
        std::fs::write(original.local_root.join(backup), b"pre-hide retained backup").unwrap();
        let mut old = legacy(&original_config);
        old.sets[0].enabled = false;
        old.sets[0].last_sync_ms = Some(89);
        old.sets[0].preserved_copies = vec![backup.into()];
        let progress_bytes = serde_json::to_vec_pretty(&old).unwrap();
        {
            let _lock = storage::lock(&engine.config_root).unwrap();
            storage::atomic_write(&engine.config_root, "config.json", &progress_bytes).unwrap();
        }
        drop(engine);
        let mut reopened = fixture.reopen(&config);
        let current = reopened.sets()[0].clone();
        assert!(current.account_id.is_none());
        assert!(!current.enabled);
        assert_eq!(current.last_sync_ms, Some(89));
        assert_eq!(current.preserved_copies, [backup]);
        let pending = reopened.pending_creations().unwrap()[0].clone();
        assert!(pending.restores_unconfirmed_attachment());
        assert!(!pending.ready_for_sharing());
        let before_rejected_cancel = state.read("pending-creations.json").unwrap();
        old.sets[0].name = "Intervening immutable name change".into();
        let changed_name_bytes = serde_json::to_vec_pretty(&old).unwrap();
        {
            let _lock = storage::lock(&reopened.config_root).unwrap();
            storage::atomic_write(&reopened.config_root, "config.json", &changed_name_bytes).unwrap();
        }
        let stale = reopened.cancel_creation(&pending).await.unwrap_err();
        assert!(matches!(stale, Error::Centeral(ref message)
            if message == "This pending folder setup changed. Refresh and review it before retrying or cancelling."),
            "wrong immutable-change rejection: {stale}");
        assert_eq!(config_bytes(&config), changed_name_bytes);
        assert_eq!(state.read("pending-creations.json").unwrap(), before_rejected_cancel);
        {
            let _lock = storage::lock(&reopened.config_root).unwrap();
            storage::atomic_write(&reopened.config_root, "config.json", &progress_bytes).unwrap();
        }
        reopened.cancel_creation(&pending).await.unwrap();
        assert_eq!(reopened.sets(), &[current]);
        assert_eq!(config_bytes(&config), progress_bytes, "Cancel replaced newer mutable progress with the original snapshot");
        assert!(reopened.pending_creations().unwrap().is_empty());
        let cancelled: serde_json::Value = serde_json::from_slice(&state.read("pending-creations.json").unwrap()).unwrap();
        assert!(cancelled["entries"].as_array().unwrap().is_empty());
        assert_eq!(cancelled["offline"], original_store["offline"], "Cancel discarded or replaced durable offline creation intent");
        assert_eq!(std::fs::read(original.local_root.join("keep.txt")).unwrap(), b"unconfirmed folder bytes");
        assert_eq!(std::fs::read(original.local_root.join(backup)).unwrap(), b"pre-hide retained backup");
        let provider = fixture.provider.lock().unwrap();
        assert_eq!(provider.registrations, registrations);
        assert_eq!(provider.records, resources);
    }).await;
    }
}

#[tokio::test]
async fn orphan_confirmation_rejects_a_cancelled_nonce_for_an_identical_recreated_descriptor() {
    with_fixture(|fixture| async move {
        let (mut engine, config) = fixture.engine();
        let folder = fixture.root.join("same-orphan");
        let root = storage::directory(&folder, true).unwrap();
        std::fs::write(folder.join("keep.txt"), b"orphan folder bytes").unwrap();
        let descriptor: SyncSet = serde_json::from_value(serde_json::json!({
            "id": "77".repeat(16), "name": "Same orphan", "local_root": folder,
            "account_id": null, "mode": "send_receive", "resource_creation_pending": true
        })).unwrap();
        // Model interruption after the actual private intent write but before
        // config publication. No raw stage or nonce bytes are fabricated.
        {
            let _lock = storage::lock(&engine.config_root).unwrap();
            engine.record_offline_creation(&descriptor, &root).unwrap();
        }
        assert!(engine.sets().is_empty());
        let original = engine.pending_creations().unwrap()[0].clone();
        assert!(original.requires_account_confirmation());
        engine.cancel_creation(&original).await.unwrap();
        assert!(engine.pending_creations().unwrap().is_empty());
        {
            let _lock = storage::lock(&engine.config_root).unwrap();
            engine.record_offline_creation(&descriptor, &root).unwrap();
        }
        let current = engine.pending_creations().unwrap()[0].clone();
        assert_eq!(current.set, original.set, "fixture changed visible descriptors instead of only the private nonce");
        assert_ne!(current, original, "recreated pending intent reused the cancelled nonce");
        let state = engine.state_dir().unwrap();
        let pending_before = state.read("pending-creations.json").unwrap();
        let config_before = config_bytes(&config);
        let unbound = engine.confirm_account(&current.set, ACCOUNT).await.unwrap_err();
        assert!(matches!(unbound, Error::Centeral(ref message)
            if message == "This pending folder setup changed. Refresh and review it before retrying or cancelling."),
            "nonce-free orphan confirmation bypassed pending identity: {unbound}");
        assert_eq!(state.read("pending-creations.json").unwrap(), pending_before);
        assert_eq!(config_bytes(&config), config_before);
        assert!(fixture.provider.lock().unwrap().registrations.is_empty());
        let stale = engine.confirm_pending_creation(&original, ACCOUNT).await.unwrap_err();
        assert!(matches!(stale, Error::Centeral(ref message)
            if message == "This pending folder setup changed. Refresh and review it before retrying or cancelling."),
            "wrong stale confirmation failure: {stale}");
        assert_eq!(state.read("pending-creations.json").unwrap(), pending_before);
        assert_eq!(config_bytes(&config), config_before);
        assert_eq!(engine.pending_creations().unwrap(), vec![current.clone()]);
        assert!(engine.sets().is_empty());
        assert!(fixture.provider.lock().unwrap().registrations.is_empty());
        assert!(fixture.provider.lock().unwrap().records.is_empty());
        assert_eq!(std::fs::read(folder.join("keep.txt")).unwrap(), b"orphan folder bytes");

        let confirmed = engine.confirm_pending_creation(&current, ACCOUNT).await.unwrap();
        assert_eq!(confirmed.id, descriptor.id);
        assert_eq!(confirmed.account_id.as_deref(), Some(ACCOUNT));
        assert!(!confirmed.resource_creation_pending);
        assert!(engine.pending_creations().unwrap().is_empty());
        assert_eq!(std::fs::read(folder.join("keep.txt")).unwrap(), b"orphan folder bytes");
        let provider = fixture.provider.lock().unwrap();
        assert_registration_namespace(&provider, &confirmed.id);
        assert_new_id_hidden_during_registration(&provider, &confirmed.id);
    }).await;
}
