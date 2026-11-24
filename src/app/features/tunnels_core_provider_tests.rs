//! Loopback SDK regression cases for publication rollback and retained ownership.
//! This is a scripted Provider contract fixture, not a native/P2P qualification.
use super::*;
use centeral_sdk::protocol::{
    AppRecord, ConnectionPolicy, DeviceRecord, Request, ResourceKey, Response,
    TunnelEndpointProtocol, TunnelRecord, ValueRange,
};
use futures::FutureExt;
use std::{future::Future, panic::AssertUnwindSafe, sync::Mutex as StdMutex};

const ACCOUNT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DEVICE: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

#[derive(Default)]
struct ProviderState {
    requests: Vec<Request>,
    tunnels: BTreeMap<String, TunnelRecord>,
    resources: BTreeMap<String, ResourceRecord>,
    values: BTreeMap<String, Vec<u8>>,
    operations: BTreeMap<String, centeral_sdk::protocol::PersistentForwardOperationRecord>,
    lose_next_open: bool,
    lose_next_close: bool,
    close_pending: bool,
    journal_path: Option<PathBuf>,
    fail_catalog: bool,
    fail_share: bool,
    fail_remove: bool,
    lost_group_admin: bool,
}

struct Provider(Arc<StdMutex<ProviderState>>);

fn failure(code: &str, message: &str) -> Response {
    Response::Error {
        code: code.into(),
        message: message.into(),
    }
}

fn group() -> GroupRecord {
    GroupRecord {
        id: "test-group".into(),
        name: "Controlled test group".into(),
        members: vec![centeral_sdk::protocol::GroupMember {
            public_key: ACCOUNT.into(),
            role: GroupRole::Admin,
        }],
        resources: Vec::new(),
        created_at: 1,
    }
}

impl centeral_sdk::Handler for Provider {
    async fn handle(&self, app_id: &str, request: Request) -> Response {
        if app_id != APP_ID {
            return failure("app", "unexpected app");
        }
        let mut state = self.0.lock().unwrap();
        state.requests.push(request.clone());
        match request {
            Request::Ping => Response::Pong,
            Request::GetIdentity => Response::Identity {
                public_key: ACCOUNT.into(),
                connection_policy: ConnectionPolicy::Open,
            },
            Request::ListDevices => Response::Devices(vec![DeviceRecord {
                id: DEVICE.into(),
                name: "Test device".into(),
                platform: "test".into(),
                added_at: 1,
                last_seen_at: 1,
                current: true,
                revoked: false,
            }]),
            Request::RegisterApp(app) => Response::App(AppRecord {
                id: APP_ID.into(),
                display_name: app.display_name,
                protocols: app.protocols,
            }),
            Request::ListGroups => {
                let mut current = group();
                if state.lost_group_admin {
                    current.members[0].role = GroupRole::Member;
                }
                Response::Groups(vec![current])
            }
            Request::RegisterTunnel(tunnel) => {
                let record = TunnelRecord {
                    endpoint_protocol: TunnelEndpointProtocol::Raw,
                    owner_app: APP_ID.into(),
                    id: tunnel.id.clone(),
                    display_name: tunnel.display_name,
                    transport: tunnel.transport,
                    host: tunnel.host,
                    port: tunnel.port,
                    allowed: Vec::new(),
                };
                state.tunnels.insert(tunnel.id, record.clone());
                Response::Tunnel(record)
            }
            Request::SetTunnelAccess {
                tunnel_id,
                target,
                allowed,
            } => {
                let Some(tunnel) = state.tunnels.get_mut(&tunnel_id) else {
                    return failure("not_found", "application tunnel does not exist");
                };
                if allowed && !tunnel.allowed.contains(&target) {
                    tunnel.allowed.push(target);
                }
                Response::Applied
            }
            Request::RemoveTunnel { tunnel_id } => {
                if state.fail_remove {
                    return failure("storage", "controlled retirement failure");
                }
                match state.tunnels.remove(&tunnel_id) {
                    Some(_) => Response::Applied,
                    None => failure("not_found", "application tunnel does not exist"),
                }
            }
            Request::RegisterResource(resource) => {
                if state.fail_catalog {
                    return failure("storage", "controlled catalog failure");
                }
                let record = ResourceRecord {
                    key: ResourceKey {
                        app_id: APP_ID.into(),
                        resource_id: resource.id.clone(),
                    },
                    display_name: resource.display_name,
                    kind: resource.kind,
                    public_key: "c".repeat(64),
                    metadata: resource.metadata,
                };
                state.resources.insert(resource.id, record.clone());
                Response::Resource(record)
            }
            Request::ShareResource { .. } if state.fail_share => {
                failure("storage", "controlled sharing failure")
            }
            Request::UnshareResource { .. } if state.lost_group_admin => failure(
                "permission_denied",
                "the local account is not a group admin",
            ),
            Request::ShareResource { .. } | Request::UnshareResource { .. } => Response::Applied,
            Request::KvPut {
                resource_id,
                key,
                value,
            } => {
                if key != DESCRIPTOR_KEY {
                    return failure("key", "unexpected key");
                }
                if !state.resources.contains_key(&resource_id) {
                    return failure(
                        "not_found",
                        "application resource is not registered or shared",
                    );
                }
                state.values.insert(resource_id, value);
                Response::Applied
            }
            Request::ListResources => {
                Response::Resources(state.resources.values().cloned().collect())
            }
            Request::KvGetSnapshotRange {
                resource_id,
                key,
                offset,
                length,
                ..
            } => {
                if key != DESCRIPTOR_KEY {
                    return failure("key", "unexpected key");
                }
                if !state.resources.contains_key(&resource_id) {
                    return failure(
                        "not_found",
                        "application resource is not registered or shared",
                    );
                }
                let value = state.values.get(&resource_id);
                let total_size = value.map_or(0, |bytes| bytes.len() as u64);
                let bytes = value.map(|bytes| {
                    let start = (offset as usize).min(bytes.len());
                    bytes[start..(start + length as usize).min(bytes.len())].to_vec()
                });
                Response::ValueRange(ValueRange {
                    value: bytes,
                    total_size,
                    content_hash: None,
                })
            }
            Request::OpenPersistentTcpForwardOperation {
                operation_id,
                expected_account,
                target,
                tunnel_id,
                local_port,
            } => {
                use centeral_sdk::protocol::{
                    PersistentForwardOperationPhase as Phase, PersistentForwardOperationRecord,
                    PersistentForwardOperationRequest, PersistentForwardRecord,
                    PersistentForwardState,
                };
                assert_eq!(expected_account, ACCOUNT);
                assert_eq!(local_port, 0);
                let journal: serde_json::Value = serde_json::from_slice(
                    &std::fs::read(state.journal_path.as_ref().expect("saved journal path"))
                        .unwrap(),
                )
                .unwrap();
                assert!(
                    journal["forward_operations"]["entries"]
                        .as_object()
                        .unwrap()
                        .values()
                        .any(|intent| {
                            intent["operation_id"] == serde_json::to_value(&operation_id).unwrap()
                                && intent["spec"]["tunnel_id"] == tunnel_id
                        }),
                    "exact caller intent must be durable before Provider Open"
                );
                let key = format!("{}:{}", operation_id.namespace, operation_id.sequence);
                let record = state
                    .operations
                    .entry(key.clone())
                    .or_insert_with(|| PersistentForwardOperationRecord {
                        operation_id,
                        account_public_key: ACCOUNT.into(),
                        provider_instance: "fixture-provider".into(),
                        provider_current: true,
                        request: Some(PersistentForwardOperationRequest {
                            target: target.clone(),
                            tunnel_id: tunnel_id.clone(),
                            local_port,
                        }),
                        phase: Phase::Open,
                        forward: Some(PersistentForwardRecord {
                            id: key,
                            target,
                            tunnel_id,
                            host: "127.0.0.1".into(),
                            port: 32123,
                            state: PersistentForwardState::Listening,
                            active_connections: 0,
                            accepted_connections: 0,
                            pending_cleanup_connections: 0,
                            untracked_cleanup_connections: 0,
                            last_error: None,
                        }),
                        close: None,
                        error: None,
                    })
                    .clone();
                if std::mem::take(&mut state.lose_next_open) {
                    // The mutation is committed, but the typed receipt is not
                    // delivered. This is a scripted ambiguous-response case,
                    // not a physical socket-disconnect test.
                    Response::Applied
                } else {
                    Response::PersistentForwardOperation(Some(record))
                }
            }
            Request::GetPersistentTcpForwardOperation {
                operation_id,
                expected_account,
            } => {
                assert_eq!(expected_account, ACCOUNT);
                let key = format!("{}:{}", operation_id.namespace, operation_id.sequence);
                Response::PersistentForwardOperation(state.operations.get(&key).cloned())
            }
            Request::ClosePersistentTcpForwardOperation {
                operation_id,
                expected_account,
            } => {
                use centeral_sdk::protocol::{
                    PersistentForwardCloseOutcome, PersistentForwardOperationPhase as Phase,
                };
                assert_eq!(expected_account, ACCOUNT);
                let key = format!("{}:{}", operation_id.namespace, operation_id.sequence);
                let pending = state.close_pending;
                let Some(record) = state.operations.get_mut(&key) else {
                    return failure("test", "test needs admitted operation");
                };
                record.phase = if pending {
                    Phase::Closing
                } else {
                    Phase::Closed
                };
                record.close = Some(PersistentForwardCloseOutcome {
                    forward_id: key,
                    local_closed: true,
                    remote_confirmed: !pending,
                    pending_connections: Vec::new(),
                    untracked_cleanup_connections: 0,
                    last_error: None,
                });
                let record = record.clone();
                if std::mem::take(&mut state.lose_next_close) {
                    Response::Applied
                } else {
                    Response::PersistentForwardOperation(Some(record))
                }
            }
            Request::RetirePersistentTcpForwardOperationsThrough {
                expected_account, ..
            } => {
                assert_eq!(expected_account, ACCOUNT);
                Response::Applied
            }
            Request::PollEvents { .. } => Response::Events(Vec::new()),
            _ => failure("test", "unexpected request"),
        }
    }
}

async fn with_provider<F, Fut>(exercise: F)
where
    F: FnOnce(Context, Arc<StdMutex<ProviderState>>) -> Fut,
    Fut: Future<Output = ()>,
{
    let directory = tempfile::tempdir().unwrap();
    let endpoint_path = directory.path().join("provider.json");
    let state = Arc::new(StdMutex::new(ProviderState::default()));
    let server = centeral_sdk::Server::bind(&endpoint_path, Provider(state.clone()))
        .await
        .unwrap();
    let endpoint: centeral_sdk::Endpoint =
        serde_json::from_slice(&std::fs::read(&endpoint_path).unwrap()).unwrap();
    let context = Context {
        account_id: ACCOUNT.into(),
        generation: 1,
        endpoint,
        config_dir: directory.path().join("config"),
    };
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let worker = tokio::spawn(server.run_until(async {
        let _ = stopped.await;
    }));
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        AssertUnwindSafe(exercise(context, state)).catch_unwind(),
    )
    .await;
    let _ = stop.send(());
    let closure = tokio::time::timeout(std::time::Duration::from_secs(5), worker).await;
    assert!(
        matches!(closure, Ok(Ok(Ok(())))),
        "owned SDK fixture must close"
    );
    match outcome.expect("bounded tunnel fixture") {
        Ok(()) => {}
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// Real engine admission for synchronous UI-validation tests only. Reuses the
/// existing owned loopback server, timeout, panic capture and stop/join path.
/// No native/P2P or published-service qualification is implied.
pub(in crate::app::features) async fn with_validation_engine<F, Fut>(exercise: F)
where
    F: FnOnce(Context, Engine) -> Fut,
    Fut: Future<Output = ()>,
{
    with_provider(|context, provider| async move {
        let engine = Engine::connect(context.clone()).await.unwrap();
        let before = provider.lock().unwrap().requests.len();
        exercise(context, engine).await;
        assert_eq!(
            provider.lock().unwrap().requests.len(),
            before,
            "invalid form validation must not issue SDK operations"
        );
    })
    .await;
}

fn publish() -> Publish {
    Publish {
        name: "Test API".into(),
        host: "127.0.0.1".into(),
        port: 8080,
        transport: TunnelTransport::Tcp,
        group_id: Some("test-group".into()),
    }
}

fn ledger(context: &Context) -> Ledger {
    serde_json::from_slice(&std::fs::read(context.config_dir.join("tunnels/owned.json")).unwrap())
        .unwrap()
}

fn created_ids(state: &ProviderState) -> Vec<String> {
    state
        .requests
        .iter()
        .filter_map(|request| match request {
            Request::RegisterTunnel(tunnel) => Some(tunnel.id.clone()),
            _ => None,
        })
        .collect()
}

fn removed_ids(state: &ProviderState) -> Vec<String> {
    state
        .requests
        .iter()
        .filter_map(|request| match request {
            Request::RemoveTunnel { tunnel_id } => Some(tunnel_id.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn catalog_failure_retires_only_the_new_owned_tunnel() {
    with_provider(|context, state| async move {
        state.lock().unwrap().fail_catalog = true;
        let engine = Engine::connect(context.clone()).await.unwrap();
        let error = engine.publish(publish()).await.unwrap_err();
        assert!(error.contains("controlled catalog failure"));
        let snapshot = engine.snapshot().await.unwrap();
        assert!(snapshot.owned.is_empty());
        assert!(ledger(&context).publications.is_empty());
        {
            let state = state.lock().unwrap();
            let created = created_ids(&state);
            assert_eq!(created.len(), 1);
            assert_eq!(removed_ids(&state), created);
            assert!(state.tunnels.is_empty());
            assert!(state.values.is_empty());
            assert!(
                !state
                    .requests
                    .iter()
                    .any(|request| matches!(request, Request::UnregisterApp))
            );
        }
        engine.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn share_failure_leaves_an_inactive_descriptor_and_no_live_tunnel() {
    with_provider(|context, state| async move {
        state.lock().unwrap().fail_share = true;
        let engine = Engine::connect(context.clone()).await.unwrap();
        let error = engine.publish(publish()).await.unwrap_err();
        assert!(error.contains("controlled sharing failure"));
        assert!(ledger(&context).publications.is_empty());
        {
            let state = state.lock().unwrap();
            let created = created_ids(&state);
            assert_eq!(created.len(), 1);
            assert_eq!(removed_ids(&state), created);
            assert!(state.tunnels.is_empty());
            assert_eq!(state.values.len(), 1);
            let descriptor: Descriptor =
                serde_json::from_slice(state.values.values().next().unwrap()).unwrap();
            assert!(!descriptor.active);
            assert_eq!(descriptor.remote.tunnel_id, created[0]);
            assert_eq!(descriptor.remote.account_id, ACCOUNT);
            assert_eq!(descriptor.remote.device_id, DEVICE);
            let active_writes = state
                .requests
                .iter()
                .filter_map(|request| match request {
                    Request::KvPut { value, .. } => {
                        serde_json::from_slice::<Descriptor>(value).ok()
                    }
                    _ => None,
                })
                .filter(|value| value.active)
                .count();
            assert_eq!(active_writes, 0);
        }
        engine.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn failed_retirement_is_journalled_and_recovery_retires_exact_previous_id() {
    with_provider(|context, state| async move {
        {
            let mut state = state.lock().unwrap();
            state.fail_share = true;
            state.fail_remove = true;
        }
        let engine = Engine::connect(context.clone()).await.unwrap();
        let error = engine.publish(publish()).await.unwrap_err();
        assert!(error.contains("Cleanup needs retry"));
        let saved = ledger(&context);
        assert_eq!(saved.publications.len(), 1);
        let original_id = saved.publications[0].descriptor.remote.tunnel_id.clone();
        let snapshot = engine.snapshot().await.unwrap();
        assert_eq!(snapshot.owned.len(), 1);
        assert!(!snapshot.owned[0].active);
        assert!(snapshot.owned[0].cleanup_error.is_some());
        assert!(
            engine
                .publish(publish())
                .await
                .unwrap_err()
                .contains("pending service cleanup")
        );
        assert_eq!(
            created_ids(&state.lock().unwrap()),
            vec![original_id.clone()]
        );
        // Model a later process opening the retained journal, not a fabricated provider ACK.
        drop(engine);
        {
            let mut state = state.lock().unwrap();
            state.fail_share = false;
            state.fail_remove = false;
        }
        let recovered = Engine::connect(context.clone()).await.unwrap();
        assert!(recovered.snapshot().await.unwrap().owned.is_empty());
        assert!(ledger(&context).publications.is_empty());
        {
            let state = state.lock().unwrap();
            assert_eq!(created_ids(&state), vec![original_id.clone()]);
            assert!(removed_ids(&state).iter().all(|id| id == &original_id));
            assert!(state.tunnels.is_empty());
            let descriptor: Descriptor =
                serde_json::from_slice(state.values.values().next().unwrap()).unwrap();
            assert!(!descriptor.active);
        }
        recovered.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn losing_group_admin_keeps_retirement_truthful_without_bricking_tunnels() {
    with_provider(|context, state| async move {
        let engine = Engine::connect(context.clone()).await.unwrap();
        let published = engine.publish(publish()).await.unwrap();
        assert_eq!(published.owned.len(), 1);
        let service_id = published.owned[0].service_id.clone();
        state.lock().unwrap().lost_group_admin = true;

        let retired = engine.remove(service_id).await.unwrap();
        assert!(retired.owned.is_empty());
        assert!(retired.groups.is_empty());
        let warning = retired.warning.as_deref().unwrap();
        assert!(warning.contains("Service closed"));
        assert!(warning.contains("inactive catalog remains shared"));
        assert!(ledger(&context).publications.is_empty());
        {
            let state = state.lock().unwrap();
            assert!(state.tunnels.is_empty());
            assert_eq!(state.values.len(), 1);
            let descriptor: Descriptor =
                serde_json::from_slice(state.values.values().next().unwrap()).unwrap();
            assert!(!descriptor.active);
            assert!(state.requests.iter().any(|request| {
                matches!(request, Request::UnshareResource { group_id, .. } if group_id == "test-group")
            }));
        }

        // Loss of group administration does not prevent a new private service.
        let mut private = publish();
        private.group_id = None;
        let next = engine.publish(private).await.unwrap();
        assert_eq!(next.owned.len(), 1);
        assert!(next.owned[0].active);
        engine.shutdown().await.unwrap();
        drop(engine);
        let reopened = Engine::connect(context).await.unwrap();
        assert!(reopened.snapshot().await.unwrap().owned.is_empty());
        reopened.shutdown().await.unwrap();
    })
    .await;
}

fn operation_remote() -> RemoteTunnel {
    RemoteTunnel {
        account_id: ACCOUNT.into(),
        device_id: "other-device".into(),
        service_id: "b".repeat(32),
        tunnel_id: "c".repeat(32),
        display_name: "Owned fixture API".into(),
        transport: TunnelTransport::Tcp,
    }
}

#[tokio::test]
async fn persistent_listener_ambiguous_open_reuses_saved_identity_and_joins_cleanup() {
    with_provider(|context, provider| async move {
        let engine = Engine::connect(context.clone()).await.unwrap();
        {
            let mut state = provider.lock().unwrap();
            let declarations = state
                .requests
                .iter()
                .filter_map(|request| match request {
                    Request::RegisterApp(app) => Some(app.protocols.as_slice()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                declarations.len(),
                1,
                "the real Engine sends one registration before opening"
            );
            assert_eq!(
                declarations[0],
                [
                    "centeral.tunnels".to_owned(),
                    "centeral.tunnel.udp".to_owned()
                ]
                .as_slice(),
                "UDP declaration must accompany the retained legacy protocol"
            );
            state.journal_path = Some(context.config_dir.join("tunnels/owned.json"));
            state.lose_next_open = true;
        }
        let mut inner = engine.0.lock().await;
        assert!(inner.open_forward(operation_remote()).await.is_err());
        let id = inner
            .forward_operations
            .entries
            .keys()
            .next()
            .unwrap()
            .clone();
        assert_eq!(ledger(&context).forward_operations.entries.len(), 1);
        inner.retry_operation(&id).await.unwrap();
        let opened = provider
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter_map(|request| match request {
                Request::OpenPersistentTcpForwardOperation { operation_id, .. } => {
                    Some(operation_id.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(opened.len(), 2);
        assert_eq!(opened[0], opened[1]);
        assert_eq!(provider.lock().unwrap().operations.len(), 1);
        provider.lock().unwrap().close_pending = true;
        assert!(inner.close_operation(&id).await.is_err());
        assert!(inner.forward_operations.entries.contains_key(&id));
        assert!(
            ledger(&context)
                .forward_operations
                .entries
                .contains_key(&id)
        );
        provider.lock().unwrap().close_pending = false;
        provider.lock().unwrap().lose_next_close = true;
        assert!(inner.close_operation(&id).await.is_err());
        assert!(inner.forward_operations.entries.contains_key(&id));
        inner.close_operation(&id).await.unwrap();
        assert!(inner.forward_operations.entries.is_empty());
        assert!(ledger(&context).forward_operations.entries.is_empty());
    })
    .await;
}

#[tokio::test]
async fn persistent_listener_restart_queries_without_reopening_or_accepting_absence() {
    with_provider(|context, provider| async move {
        let engine = Engine::connect(context.clone()).await.unwrap();
        provider.lock().unwrap().journal_path = Some(context.config_dir.join("tunnels/owned.json"));
        let id = {
            let mut inner = engine.0.lock().await;
            inner.open_forward(operation_remote()).await.unwrap();
            inner
                .forward_operations
                .entries
                .keys()
                .next()
                .unwrap()
                .clone()
        };
        drop(engine);
        provider.lock().unwrap().operations.clear(); // deliberate unknown outcome, not closure
        let recovered = Engine::connect(context.clone()).await.unwrap();
        let rows = recovered.snapshot().await.unwrap().forwards;
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].can_retry && !rows[0].address_available);
        assert!(recovered.retry_forward(id.clone()).await.is_err());
        assert!(recovered.close_forward(id).await.is_err());
        assert_eq!(ledger(&context).forward_operations.entries.len(), 1);
        assert_eq!(
            provider
                .lock()
                .unwrap()
                .requests
                .iter()
                .filter(|request| matches!(
                    request,
                    Request::OpenPersistentTcpForwardOperation { .. }
                ))
                .count(),
            1
        );
    })
    .await;
}
