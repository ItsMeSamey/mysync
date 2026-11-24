//! Private authored integration tests; include as a child of core lib.rs.
//! Uses actual SDK IPC and an owned in-memory resource provider, not OS/peer sync.
//! No test or build has been run by the author.
use super::*;
use centeral_sdk::protocol::{
    ConnectionPolicy, GroupRole, Request, ResourceAccessGrant, ResourceAccessRecord, ResourceKey,
    ResourceKind, ResourceRecord, Response,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, oneshot};

#[derive(Clone, Copy, Default)]
enum AccessProfile {
    #[default]
    OwnerWritable,
    OwnerReadOnly,
    SpectatorOnly,
    OwnerReadOnlyAndMember,
    MemberOnly,
}

impl AccessProfile {
    fn effective(self) -> (bool, Vec<ResourceAccessGrant>) {
        let group = |role| ResourceAccessGrant::Group {
            group_id: "owned-bundle-test-group".into(),
            role,
        };
        match self {
            Self::OwnerWritable => (
                true,
                vec![ResourceAccessGrant::LocalOwner { can_write: true }],
            ),
            Self::OwnerReadOnly => (
                false,
                vec![ResourceAccessGrant::LocalOwner { can_write: false }],
            ),
            Self::SpectatorOnly => (false, vec![group(GroupRole::Spectator)]),
            Self::OwnerReadOnlyAndMember => (
                true,
                vec![
                    ResourceAccessGrant::LocalOwner { can_write: false },
                    group(GroupRole::Member),
                ],
            ),
            Self::MemberOnly => (true, vec![group(GroupRole::Member)]),
        }
    }
}

#[derive(Default)]
struct ProviderState {
    records: BTreeMap<String, ResourceRecord>,
    registrations: Vec<String>,
    requests: Vec<&'static str>,
    unexpected: usize,
    lose_first_reply: bool,
    deny_local_owner: bool,
    access_profile: AccessProfile,
    fail_access_for: Option<String>,
    fail_access_at: Option<usize>,
    substitute_after_access: Option<(String, String)>,
}

struct BundleHandler {
    state: Arc<Mutex<ProviderState>>,
    registration_committed: Arc<Notify>,
}

impl centeral_sdk::Handler for BundleHandler {
    async fn handle(&self, app_id: &str, request: Request) -> Response {
        // No synchronous lock is held while the intentionally missing reply waits.
        let (response, lose_reply) = {
            let mut state = self.state.lock().unwrap();
            match request {
                Request::Ping => (Response::Pong, false),
                Request::GetIdentity => (
                    Response::Identity {
                        public_key: "aa".repeat(32),
                        connection_policy: ConnectionPolicy::Open,
                    },
                    false,
                ),
                Request::ListResources => {
                    state.requests.push("list");
                    (
                        Response::Resources(state.records.values().cloned().collect()),
                        false,
                    )
                }
                Request::GetResourceAccess {
                    resource_id,
                    expected_public_key,
                } => {
                    state.requests.push("access");
                    let record = state
                        .records
                        .get(&resource_id)
                        .expect("access to unknown fixture resource")
                        .clone();
                    assert_eq!(record.public_key, expected_public_key);
                    let access_number = state
                        .requests
                        .iter()
                        .filter(|request| **request == "access")
                        .count();
                    if state.fail_access_for.as_deref() == Some(resource_id.as_str())
                        || state.fail_access_at == Some(access_number)
                    {
                        state.fail_access_for = None;
                        state.fail_access_at = None;
                        return Response::Error {
                            code: "fixture_access_failed".into(),
                            message: "owned capability RPC failed after registration reply".into(),
                        };
                    }
                    let (can_write, grants) = if state.deny_local_owner {
                        (true, vec![ResourceAccessGrant::LegacyLocal])
                    } else {
                        state.access_profile.effective()
                    };
                    let response = Response::ResourceAccess(ResourceAccessRecord {
                        key: record.key.clone(),
                        public_key: record.public_key.clone(),
                        can_read: true,
                        can_write,
                        // LegacyLocal deliberately has effective write rights but
                        // is not evidence of a new space's LocalOwner identity.
                        grants,
                    });
                    // Assemble the legitimate last access response before changing
                    // an earlier descriptor; only the final listing sees substitution.
                    if state
                        .substitute_after_access
                        .as_ref()
                        .is_some_and(|(trigger, _)| trigger == &resource_id)
                    {
                        let (_, target) = state.substitute_after_access.take().unwrap();
                        state.records.get_mut(&target).unwrap().public_key = "fe".repeat(32);
                    }
                    (response, false)
                }
                Request::RegisterResource(registration) => {
                    state.requests.push("register");
                    state.registrations.push(registration.id.clone());
                    assert!(
                        !state.records.contains_key(&registration.id),
                        "duplicate registration after ambiguous reply"
                    );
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
                    let lose = state.lose_first_reply;
                    state.lose_first_reply = false;
                    (Response::Resource(record), lose)
                }
                _ => {
                    state.unexpected += 1;
                    (
                        Response::Error {
                            code: "fixture_unexpected".into(),
                            message:
                                "no data or grant request is permitted during bundle preflight"
                                    .into(),
                        },
                        false,
                    )
                }
            }
        };
        if lose_reply {
            self.registration_committed.notify_one();
            // Provider shutdown drops this authenticated connection without ever
            // serializing the successful registration reply to the client.
            std::future::pending::<()>().await;
        }
        response
    }
}

struct RpcFixture {
    endpoint: PathBuf,
    stop: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    committed: Arc<Notify>,
}
impl RpcFixture {
    fn stop_normally(&self) {
        if let Some(stop) = self.stop.lock().unwrap().take() {
            let _ = stop.send(());
        }
    }
    async fn client(&self) -> Client {
        Client::connect_to(APP_ID, &self.endpoint).await.unwrap()
    }
}

async fn with_provider<F, Fut>(endpoint: PathBuf, state: Arc<Mutex<ProviderState>>, exercise: F)
where
    F: FnOnce(RpcFixture) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let committed = Arc::new(Notify::new());
    let server = centeral_sdk::Server::bind(
        &endpoint,
        BundleHandler {
            state: state.clone(),
            registration_committed: committed.clone(),
        },
    )
    .await
    .unwrap();
    let (stop, stopped) = oneshot::channel();
    let stop = Arc::new(Mutex::new(Some(stop)));
    let mut server_task = tokio::spawn(server.run_until(async move {
        let _ = stopped.await;
    }));
    let mut exercise_task = tokio::spawn(exercise(RpcFixture {
        endpoint: endpoint.clone(),
        stop: stop.clone(),
        committed,
    }));
    let result = tokio::time::timeout(Duration::from_secs(30), &mut exercise_task).await;
    if result.is_err() {
        exercise_task.abort();
        let _ = exercise_task.await;
    }
    if let Some(stop) = stop.lock().unwrap().take() {
        let _ = stop.send(());
    }
    let closed = tokio::time::timeout(Duration::from_secs(5), &mut server_task).await;
    if closed.is_err() {
        server_task.abort();
        let _ = server_task.await;
    }
    // Report original failure only after owned server closure was attempted/joined.
    result
        .expect("bundle exercise timed out")
        .expect("bundle exercise failed");
    closed
        .expect("bundle provider failed normal shutdown")
        .expect("provider panicked")
        .expect("provider failed");
    assert!(!endpoint.exists());
    assert_eq!(
        state.lock().unwrap().unexpected,
        0,
        "bundle preflight issued a data/grant request"
    );
}

fn fresh_set(root: &std::path::Path) -> SyncSet {
    serde_json::from_value(serde_json::json!({
        "id": "12".repeat(16), "name": "Owned creation", "local_root": root,
        "account_id": "aa".repeat(32), "mode": "send_receive",
        "resource_creation_pending": true
    }))
    .unwrap()
}
fn record(set: &SyncSet, id: String, kind: ResourceKind, key_byte: &str) -> ResourceRecord {
    ResourceRecord {
        key: ResourceKey {
            app_id: APP_ID.into(),
            resource_id: id,
        },
        display_name: "Observed fixture resource".into(),
        kind,
        public_key: key_byte.repeat(32),
        metadata: resource_metadata(set),
    }
}
fn journal_bytes(state: &cap_std::fs::Dir, set: &SyncSet) -> Vec<u8> {
    state.read(format!("{}.bundle.json", set.id)).unwrap()
}
fn assert_binding_error(error: Error, needle: &str) {
    assert!(
        matches!(error, Error::Centeral(ref message) if message.contains(needle)),
        "wrong binding failure: {error}"
    );
}

#[tokio::test]
async fn registration_reply_identity_survives_a_substituted_final_listing() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let set = fresh_set(&root);
    let files = files_resource(&set.id);
    let entries = entries_resource(&set.id);
    let state_path = root.join("state");
    let provider = Arc::new(Mutex::new(ProviderState {
        substitute_after_access: Some((entries, files.clone())),
        ..Default::default()
    }));
    let exercise_set = set.clone();
    with_provider(
        root.join("endpoint.json"),
        provider.clone(),
        move |rpc| async move {
            let state = storage::directory(&state_path, true).unwrap();
            let _operation = storage::lock(&state).unwrap();
            let client = rpc.client().await;
            let error = sync_access::ensure_sync_bundle(&client, &exercise_set, &state)
                .await
                .unwrap_err();
            assert_binding_error(error, "resource descriptor or public key changed");
            let bytes = journal_bytes(&state, &exercise_set);
            let saved: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            for (index, id) in [
                files_resource(&exercise_set.id),
                manifest_resource(&exercise_set.id),
                entries_resource(&exercise_set.id),
            ]
            .iter()
            .enumerate()
            {
                assert_eq!(
                    saved["resources"][id]["public_key"],
                    format!("{:064x}", index + 1),
                    "registration reply identity was discarded"
                );
            }
            // Reopening against the same substituted listing must not replace pins.
            drop(client);
            let client = rpc.client().await;
            let error = sync_access::ensure_sync_bundle(&client, &exercise_set, &state)
                .await
                .unwrap_err();
            assert_binding_error(error, "resource descriptor or public key changed");
            assert_eq!(journal_bytes(&state, &exercise_set), bytes);
        },
    )
    .await;
    let provider = provider.lock().unwrap();
    assert!(
        provider.substitute_after_access.is_none(),
        "substitution trigger was never exercised"
    );
    assert_eq!(provider.records[&files].public_key, "fe".repeat(32));
    assert_eq!(
        provider.registrations,
        [
            files_resource(&set.id),
            manifest_resource(&set.id),
            entries_resource(&set.id)
        ]
    );
    assert_eq!(
        provider.requests,
        [
            "list", "register", "access", "register", "access", "register", "access", "list",
            "list"
        ]
    );
}

#[tokio::test]
async fn lost_first_registration_reply_reopens_exact_intent_without_duplicate_registration() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let set = fresh_set(&root);
    let state_path = root.join("state");
    let provider = Arc::new(Mutex::new(ProviderState {
        lose_first_reply: true,
        ..Default::default()
    }));
    let endpoint = root.join("endpoint.json");
    let first_set = set.clone();
    let first_path = state_path.clone();
    with_provider(endpoint.clone(), provider.clone(), move |rpc| async move {
        let state = storage::directory(&first_path, true).unwrap();
        let _operation = storage::lock(&state).unwrap();
        let client = rpc.client().await;
        let ensure = sync_access::ensure_sync_bundle(&client, &first_set, &state);
        tokio::pin!(ensure);
        tokio::select! {
            _ = rpc.committed.notified() => {},
            early = &mut ensure => panic!("registration unexpectedly returned before lost reply: {early:?}"),
        }
        rpc.stop_normally();
        assert!(ensure.await.is_err(), "a missing reply was reported as registration success");
        let bytes = journal_bytes(&state, &first_set);
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(value["resources"].as_object().unwrap().values().all(|pin| pin["public_key"].is_null()));
        assert_eq!(value["intent_metadata"], serde_json::to_value(resource_metadata(&first_set)).unwrap());
    }).await;
    let first = provider
        .lock()
        .unwrap()
        .records
        .get(&files_resource(&set.id))
        .unwrap()
        .clone();
    assert_eq!(
        provider.lock().unwrap().registrations,
        [files_resource(&set.id)]
    );
    let retry_set = set.clone();
    let retry_path = state_path.clone();
    with_provider(endpoint, provider.clone(), move |rpc| async move {
        // A new filesystem handle and client/server generation must load saved intent.
        let state = storage::directory(&retry_path, false).unwrap();
        let _operation = storage::lock(&state).unwrap();
        let client = rpc.client().await;
        let bundle = sync_access::ensure_sync_bundle(&client, &retry_set, &state)
            .await
            .unwrap();
        assert_eq!(bundle.len(), 3);
        assert_eq!(bundle[0], first);
        let bytes = journal_bytes(&state, &retry_set);
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        for record in &bundle {
            assert_eq!(
                value["resources"][&record.key.resource_id]["public_key"],
                record.public_key
            );
        }
        // A fully observed retry makes no registrations and leaves the journal identical.
        assert_eq!(
            sync_access::ensure_sync_bundle(&client, &retry_set, &state)
                .await
                .unwrap(),
            bundle
        );
        assert_eq!(journal_bytes(&state, &retry_set), bytes);
    })
    .await;
    assert_eq!(
        provider.lock().unwrap().registrations,
        [
            files_resource(&set.id),
            manifest_resource(&set.id),
            entries_resource(&set.id)
        ]
    );
}

#[tokio::test]
async fn unknown_observation_requires_exact_metadata_and_local_owner_before_creation() {
    for invalid in ["metadata", "owner"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let set = fresh_set(&root);
        let state_path = root.join("state");
        let state = storage::directory(&state_path, true).unwrap();
        sync_bundle_journal::BundleJournal::open(&state, &set).unwrap();
        let before = journal_bytes(&state, &set);
        drop(state);
        let mut observed = record(
            &set,
            files_resource(&set.id),
            ResourceKind::Hyperdrive,
            "23",
        );
        if invalid == "metadata" {
            observed.metadata.insert(
                "centeralsync.name".into(),
                "different creation intent".into(),
            );
        }
        let provider = Arc::new(Mutex::new(ProviderState {
            records: BTreeMap::from([(observed.key.resource_id.clone(), observed)]),
            deny_local_owner: invalid == "owner",
            ..Default::default()
        }));
        with_provider(
            root.join("endpoint.json"),
            provider.clone(),
            move |rpc| async move {
                let state = storage::directory(&state_path, false).unwrap();
                let _operation = storage::lock(&state).unwrap();
                let client = rpc.client().await;
                let error = sync_access::ensure_sync_bundle(&client, &set, &state)
                    .await
                    .unwrap_err();
                assert_binding_error(
                    error,
                    if invalid == "metadata" {
                        "resource descriptor or public key changed"
                    } else {
                        "not owned by this account"
                    },
                );
                assert_eq!(journal_bytes(&state, &set), before);
            },
        )
        .await;
        let provider = provider.lock().unwrap();
        assert!(provider.registrations.is_empty());
        assert_eq!(
            provider.requests,
            if invalid == "metadata" {
                vec!["list"]
            } else {
                vec!["list", "access"]
            }
        );
    }
}

#[tokio::test]
async fn partially_bound_key_cannot_be_replaced_or_recreated_after_restart() {
    for changed in ["replacement", "missing", "account"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let mut set = fresh_set(&root);
        let state_path = root.join("state");
        let state = storage::directory(&state_path, true).unwrap();
        let known = record(
            &set,
            files_resource(&set.id),
            ResourceKind::Hyperdrive,
            "34",
        );
        let mut journal = sync_bundle_journal::BundleJournal::open(&state, &set).unwrap();
        journal.record(&state, &known).unwrap();
        let before = journal_bytes(&state, &set);
        drop(journal);
        drop(state);
        let mut records = BTreeMap::from([(known.key.resource_id.clone(), known)]);
        match changed {
            "replacement" => records.values_mut().next().unwrap().public_key = "45".repeat(32),
            "missing" => records.clear(),
            "account" => set.account_id = Some("bb".repeat(32)),
            _ => unreachable!(),
        }
        let provider = Arc::new(Mutex::new(ProviderState {
            records,
            ..Default::default()
        }));
        with_provider(
            root.join("endpoint.json"),
            provider.clone(),
            move |rpc| async move {
                let state = storage::directory(&state_path, false).unwrap();
                let _operation = storage::lock(&state).unwrap();
                let client = rpc.client().await;
                let error = sync_access::ensure_sync_bundle(&client, &set, &state)
                    .await
                    .unwrap_err();
                assert_binding_error(
                    error,
                    match changed {
                        "replacement" => "resource descriptor or public key changed",
                        "missing" => "previously bound resource is missing",
                        "account" => "account, application or attachment changed",
                        _ => unreachable!(),
                    },
                );
                assert_eq!(journal_bytes(&state, &set), before);
            },
        )
        .await;
        let provider = provider.lock().unwrap();
        assert!(provider.registrations.is_empty());
        assert_eq!(
            provider.requests,
            if changed == "account" {
                vec![]
            } else {
                vec!["list"]
            }
        );
    }
}

#[tokio::test]
async fn completed_fresh_bundle_reopens_receive_only_with_current_read_only_rights() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let set = fresh_set(&root);
    let state_path = root.join("state");
    let endpoint = root.join("endpoint.json");
    let provider = Arc::new(Mutex::new(ProviderState::default()));
    let initial_set = set.clone();
    let initial_path = state_path.clone();
    with_provider(endpoint.clone(), provider.clone(), move |rpc| async move {
        let state = storage::directory(&initial_path, true).unwrap();
        let _operation = storage::lock(&state).unwrap();
        let client = rpc.client().await;
        let bundle = sync_access::ensure_sync_bundle(&client, &initial_set, &state)
            .await
            .unwrap();
        assert_eq!(bundle.len(), 3);
        let journal: serde_json::Value =
            serde_json::from_slice(&journal_bytes(&state, &initial_set)).unwrap();
        assert_eq!(journal["initial_admission_complete"], true);
    })
    .await;
    let expected_records = provider.lock().unwrap().records.clone();
    let registrations = provider.lock().unwrap().registrations.clone();
    let shared = provider.clone();
    let mut resumed_set = set;
    resumed_set.mode = SyncMode::ReceiveOnly;
    resumed_set.resource_creation_pending = false;
    with_provider(endpoint, provider.clone(), move |rpc| async move {
        let state = storage::directory(&state_path, false).unwrap();
        let _operation = storage::lock(&state).unwrap();
        let before = journal_bytes(&state, &resumed_set);
        for profile in [AccessProfile::OwnerReadOnly, AccessProfile::SpectatorOnly] {
            shared.lock().unwrap().access_profile = profile;
            let client = rpc.client().await;
            let actual = sync_access::ensure_sync_bundle(&client, &resumed_set, &state)
                .await
                .unwrap();
            let actual: BTreeMap<_, _> = actual
                .into_iter()
                .map(|record| (record.key.resource_id.clone(), record))
                .collect();
            assert_eq!(actual, expected_records);
            assert_eq!(journal_bytes(&state, &resumed_set), before);
            assert_eq!(shared.lock().unwrap().registrations, registrations);
        }
    })
    .await;
    assert_eq!(provider.lock().unwrap().registrations.len(), 3);
}

#[tokio::test]
async fn registration_reply_pin_survives_capability_failure_and_blocks_replacement_retry() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let set = fresh_set(&root);
    let files = files_resource(&set.id);
    let state_path = root.join("state");
    let endpoint = root.join("endpoint.json");
    let provider = Arc::new(Mutex::new(ProviderState {
        fail_access_for: Some(files.clone()),
        ..Default::default()
    }));
    let initial_set = set.clone();
    let initial_path = state_path.clone();
    with_provider(endpoint.clone(), provider.clone(), move |rpc| async move {
        let state = storage::directory(&initial_path, true).unwrap();
        let _operation = storage::lock(&state).unwrap();
        let client = rpc.client().await;
        let error = sync_access::ensure_sync_bundle(&client, &initial_set, &state)
            .await
            .unwrap_err();
        assert_binding_error(error, "capability RPC failed after registration reply");
        let journal: serde_json::Value =
            serde_json::from_slice(&journal_bytes(&state, &initial_set)).unwrap();
        assert_eq!(
            journal["resources"][files_resource(&initial_set.id)]["public_key"],
            format!("{:064x}", 1)
        );
        assert_eq!(journal["initial_admission_complete"], false);
    })
    .await;
    {
        let mut observed = provider.lock().unwrap();
        assert!(
            observed.fail_access_for.is_none(),
            "failure was not exercised"
        );
        assert_eq!(observed.registrations, std::slice::from_ref(&files));
        assert_eq!(observed.requests, ["list", "register", "access"]);
        observed.records.get_mut(&files).unwrap().public_key = "ed".repeat(32);
        observed.requests.clear();
    }
    with_provider(endpoint, provider.clone(), move |rpc| async move {
        let state = storage::directory(&state_path, false).unwrap();
        let _operation = storage::lock(&state).unwrap();
        let before = journal_bytes(&state, &set);
        let client = rpc.client().await;
        let error = sync_access::ensure_sync_bundle(&client, &set, &state)
            .await
            .unwrap_err();
        assert_binding_error(error, "resource descriptor or public key changed");
        assert_eq!(journal_bytes(&state, &set), before);
    })
    .await;
    let provider = provider.lock().unwrap();
    assert_eq!(provider.registrations, [files]);
    assert_eq!(
        provider.requests,
        ["list"],
        "replacement reached capability/registration RPC"
    );
}

#[tokio::test]
async fn all_reply_pins_without_final_capability_success_do_not_complete_initial_admission() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let set = fresh_set(&root);
    let state_path = root.join("state");
    let endpoint = root.join("endpoint.json");
    let provider = Arc::new(Mutex::new(ProviderState {
        // Three per-registration checks succeed. Fail the last check in the
        // final complete-bundle capability pass, after every reply is pinned.
        fail_access_at: Some(6),
        ..Default::default()
    }));
    let initial_set = set.clone();
    let initial_path = state_path.clone();
    with_provider(endpoint.clone(), provider.clone(), move |rpc| async move {
        let state = storage::directory(&initial_path, true).unwrap();
        let _operation = storage::lock(&state).unwrap();
        let client = rpc.client().await;
        let error = sync_access::ensure_sync_bundle(&client, &initial_set, &state)
            .await
            .unwrap_err();
        assert_binding_error(error, "capability RPC failed after registration reply");
        let journal: serde_json::Value =
            serde_json::from_slice(&journal_bytes(&state, &initial_set)).unwrap();
        let pins = journal["resources"].as_object().unwrap();
        assert_eq!(pins.len(), 3);
        assert!(
            pins.values()
                .all(|pin| pin["public_key"].as_str().is_some())
        );
        assert_eq!(journal["initial_admission_complete"], false);
    })
    .await;
    assert_eq!(provider.lock().unwrap().registrations.len(), 3);
    assert!(provider.lock().unwrap().fail_access_at.is_none());
    assert_eq!(
        provider
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|request| **request == "access")
            .count(),
        6
    );
    let shared = provider.clone();
    with_provider(endpoint, provider.clone(), move |rpc| async move {
        let state = storage::directory(&state_path, false).unwrap();
        let _operation = storage::lock(&state).unwrap();
        let before = journal_bytes(&state, &set);
        for legacy in [true, false] {
            {
                let mut observed = shared.lock().unwrap();
                observed.deny_local_owner = legacy;
                observed.access_profile = AccessProfile::MemberOnly;
                observed.requests.clear();
            }
            let client = rpc.client().await;
            let error = sync_access::ensure_sync_bundle(&client, &set, &state)
                .await
                .unwrap_err();
            assert_binding_error(error, "not owned by this account");
            assert_eq!(journal_bytes(&state, &set), before);
            let observed = shared.lock().unwrap();
            assert_eq!(observed.requests, ["list", "access"]);
            assert_eq!(observed.registrations.len(), 3);
        }
    })
    .await;
}

#[tokio::test]
async fn initial_owner_presence_uses_effective_write_rights_but_member_alone_is_not_owner() {
    for has_owner in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let set = fresh_set(&root);
        let state_path = root.join("state");
        let provider = Arc::new(Mutex::new(ProviderState {
            access_profile: if has_owner {
                AccessProfile::OwnerReadOnlyAndMember
            } else {
                AccessProfile::MemberOnly
            },
            ..Default::default()
        }));
        with_provider(
            root.join("endpoint.json"),
            provider.clone(),
            move |rpc| async move {
                let state = storage::directory(&state_path, true).unwrap();
                let _operation = storage::lock(&state).unwrap();
                let client = rpc.client().await;
                let result = sync_access::ensure_sync_bundle(&client, &set, &state).await;
                if has_owner {
                    assert_eq!(result.unwrap().len(), 3);
                } else {
                    assert_binding_error(result.unwrap_err(), "not owned by this account");
                }
                let journal: serde_json::Value =
                    serde_json::from_slice(&journal_bytes(&state, &set)).unwrap();
                assert_eq!(journal["initial_admission_complete"], has_owner);
            },
        )
        .await;
        assert_eq!(
            provider.lock().unwrap().registrations.len(),
            if has_owner { 3 } else { 1 }
        );
    }
}
