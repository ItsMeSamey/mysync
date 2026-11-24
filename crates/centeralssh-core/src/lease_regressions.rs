//! Focused regressions for main/standalone shared shell ownership.
include!("ambiguous_claim_test.rs");
use super::*;
use centeral_sdk::protocol::{Request, Response};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

struct Fixture {
    root: PathBuf,
    endpoint: PathBuf,
    owner: ServiceOwner,
    reject_record: Arc<AtomicBool>,
    direct_leases: Arc<std::sync::Mutex<Vec<Arc<centeral_sdk::OwnedTunnelPublication>>>>,
}

struct ControlledFixture {
    client: Arc<Client>,
    reject_record: Arc<AtomicBool>,
}

impl centeral_sdk::Handler for ControlledFixture {
    async fn handle(&self, app_id: &str, request: Request) -> Response {
        if matches!(&request, Request::KvPut { key, .. } if key == RECORD_KEY)
            && self.reject_record.load(Ordering::SeqCst)
        {
            return Response::Error {
                code: "fixture_metadata_unavailable".into(),
                message: "owned fixture rejected the post-claim directory record".into(),
            };
        }
        forward_fixture_request(&self.client, app_id, request).await
    }
}

/// A real Provider runtime owns the worker, IPC and storage lifetimes. The front
/// test server only counts or injects the explicitly selected response.
pub(super) struct ProviderBackend {
    pub(super) client: Arc<Client>,
    runtime: Option<centeral::service::ServiceRuntime>,
    _endpoint_root: tempfile::TempDir,
}

impl ProviderBackend {
    pub(super) async fn start(data: PathBuf) -> Self {
        let endpoint_root = tempfile::tempdir().unwrap();
        let endpoint = endpoint_root.path().join("backend.json");
        let runtime = centeral::service::start_with_identity_at(data, None, None, &endpoint)
            .await
            .unwrap();
        let client = Client::connect_to(APP_ID, &endpoint)
            .await
            .unwrap()
            .pin_provider_generation()
            .await
            .unwrap();
        Self {
            client: Arc::new(client),
            runtime: Some(runtime),
            _endpoint_root: endpoint_root,
        }
    }

    pub(super) async fn shutdown(mut self) -> std::result::Result<(), String> {
        let runtime = self.runtime.take().expect("fixture runtime");
        let result = tokio::time::timeout(Duration::from_secs(5), runtime.clone().shutdown()).await;
        // On a failed deadline the last runtime guard still closes admission;
        // return the failure and never imply that its joins completed.
        drop(runtime);
        result.map_err(|_| "real Provider runtime shutdown exceeded its deadline".into())
    }
}

pub(super) async fn forward_fixture_request(
    client: &Client,
    app_id: &str,
    request: Request,
) -> Response {
    if app_id != APP_ID {
        return Response::Error {
            code: "fixture_app_id".into(),
            message: "fixture received an unexpected application identity".into(),
        };
    }
    match client.request(request).await {
        Ok(response) => response,
        Err(centeral_sdk::Error::Rejected { code, message }) => Response::Error { code, message },
        Err(error) => Response::Error {
            code: "fixture_transport".into(),
            message: error.to_string(),
        },
    }
}

fn host(port: u16, byte: &str) -> HostEndpoint {
    HostEndpoint {
        port,
        capability: centeral_sdk::host_control::ControlCapability::from_hex(&byte.repeat(32))
            .unwrap(),
    }
}

async fn fixture<F, Fut>(scenario: F)
where
    F: FnOnce(Fixture) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let provider = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let endpoint = provider.path().join("provider.json");
    let reject_record = Arc::new(AtomicBool::new(false));
    let direct_leases = Arc::new(std::sync::Mutex::new(Vec::new()));
    let backend = ProviderBackend::start(provider.path().join("data")).await;
    let server = centeral_sdk::Server::bind(
        &endpoint,
        ControlledFixture {
            client: backend.client.clone(),
            reject_record: reject_record.clone(),
        },
    )
    .await
    .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let mut servers = tokio::task::JoinSet::new();
    servers.spawn(server.run_until(async {
        let _ = stopped.await;
    }));
    let engine = SshEngine::open_with_endpoint(config.path().into(), endpoint.clone()).unwrap();
    let owner = engine.current_owner().await.unwrap();
    drop(engine);
    let mut exercise = tokio::spawn(scenario(Fixture {
        root: config.path().into(),
        endpoint,
        owner: owner.clone(),
        reject_record: reject_record.clone(),
        direct_leases: direct_leases.clone(),
    }));
    let outcome = tokio::time::timeout(Duration::from_secs(30), &mut exercise).await;
    let timed_out = outcome.is_err();
    let joined = match outcome {
        Ok(result) => Some(result),
        Err(_) => {
            exercise.abort();
            let _ = exercise.await;
            None
        }
    };

    // Only this isolated Provider's account/device can be retired here. Keep the
    // fixture alive through cleanup, including after a scenario assertion fails.
    reject_record.store(false, Ordering::SeqCst);
    let cleanup = tokio::time::timeout(Duration::from_secs(5), async {
        let direct = std::mem::take(&mut *direct_leases.lock().unwrap());
        let mut failures = Vec::new();
        for lease in direct {
            if let Err(error) = lease.close(None).await {
                failures.push(error.to_string());
            }
        }
        let mut publications = RUNTIME_PUBLICATIONS.lock().await;
        let keys = publications
            .keys()
            .filter(|(account, device, _)| {
                account == &owner.account_id && device == &owner.device_id
            })
            .cloned()
            .collect::<Vec<_>>();
        for key in keys {
            if let Some(publication) = publications.get(&key)
                && let Err(error) = retire_runtime_publication(publication).await
            {
                failures.push(error.to_string());
            }
            publications.remove(&key);
        }
        failures
    })
    .await;
    // A failed close remains a failed check. Drop only this fixture's remaining
    // guards before stopping IPC so timeout cannot strand a static File lease.
    let forced_local_release = if cleanup.is_err() {
        tokio::time::timeout(Duration::from_secs(5), async {
            RUNTIME_PUBLICATIONS
                .lock()
                .await
                .retain(|(account, device, _), _| {
                    account != &owner.account_id || device != &owner.device_id
                });
        })
        .await
    } else {
        Ok(())
    };
    let _ = stop.send(());
    let server_stopped = tokio::time::timeout(Duration::from_secs(5), servers.join_next()).await;
    if server_stopped.is_err() {
        servers.abort_all();
        while servers.join_next().await.is_some() {}
    }
    let backend_stopped = backend.shutdown().await;
    assert!(
        !timed_out,
        "owned shell scenario timed out; its task was aborted and joined"
    );
    joined.unwrap().unwrap();
    assert!(
        forced_local_release.is_ok(),
        "timed-out fixture could not release its own static guards; closure remains unverified"
    );
    assert!(
        cleanup.as_ref().is_ok_and(|errors| errors.is_empty()),
        "owned publication cleanup did not settle: {cleanup:?}"
    );
    server_stopped
        .expect("private IPC server did not stop")
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(servers.is_empty());
    backend_stopped.expect("private Provider workers and storage did not finish");
}

async fn save(engine: &mut SshEngine, owner: &ServiceOwner, name: &str) -> ServiceConfig {
    engine
        .add_or_update_service_owned(
            &SshEngine::new_service_id(),
            name,
            "127.0.0.1",
            22120,
            vec![],
            owner.clone(),
        )
        .await
        .unwrap()
}

fn assert_busy(error: Error) {
    assert!(
        publication_lease::is_busy(&error),
        "expected a specific busy lease, got {error}"
    );
}

/// Model an orderly runtime handoff while preserving an old UI's confirmation
/// snapshot. The Provider actually retires the lease; no table is fabricated.
pub(super) async fn close_retained_lease_for_fixture(owner: &ServiceOwner, id: &str) {
    let key = (owner.account_id.clone(), owner.device_id.clone(), id.into());
    let publications = RUNTIME_PUBLICATIONS.lock().await;
    let publication = publications
        .get(&key)
        .expect("fixture's retained publication");
    let lease = publication
        .runtime_owner
        .as_ref()
        .expect("fixture's owned live lease");
    assert!(
        !lease.is_closed(),
        "fixture must begin with a live exact owned lease"
    );
    lease.close(None).await.unwrap();
    assert!(
        lease.is_closed(),
        "exact owned lease must settle before handoff"
    );
    // Some callers deliberately reject all listing. The successful exact close
    // acknowledgement is required here; callers retain their inventory checks.
}

#[test]
fn held_service_process() {
    use std::io::{Read, Write};
    let Some(description) = std::env::var_os("CENTERAL_CORE_LEASE_HOLDER") else {
        return;
    };
    let (root, account, device, service): (PathBuf, String, String, String) =
        serde_json::from_str(&description.to_string_lossy()).unwrap();
    let _lease = PublicationLease::try_acquire(&root, (&account, &device, &service)).unwrap();
    println!("\nCENTERAL_CORE_LEASE_HELD");
    std::io::stdout().flush().unwrap();
    let mut byte = [0];
    // Closing the parent's owned stdin releases the fixture normally.
    assert_eq!(std::io::stdin().read(&mut byte).unwrap(), 0);
}

async fn with_held_service<Fut>(root: PathBuf, owner: ServiceOwner, id: String, scenario: Fut)
where
    Fut: Future<Output = ()> + Send + 'static,
{
    use std::process::Stdio;
    use tokio::io::AsyncBufReadExt;
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "lease_regressions::held_service_process",
            "--nocapture",
        ])
        .env(
            "CENTERAL_CORE_LEASE_HOLDER",
            serde_json::to_string(&(root, owner.account_id, owner.device_id, id)).unwrap(),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
    let ready = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match lines.next_line().await {
                Ok(Some(line)) if line == "CENTERAL_CORE_LEASE_HELD" => return Ok(true),
                Ok(Some(_)) => {}
                Ok(None) => return Ok(false),
                Err(error) => return Err(error),
            }
        }
    })
    .await;
    let mut work = None;
    let mut outcome = None;
    if matches!(ready, Ok(Ok(true))) {
        work = Some(tokio::spawn(scenario));
        outcome = Some(tokio::time::timeout(Duration::from_secs(10), work.as_mut().unwrap()).await);
    }
    if matches!(&outcome, Some(Err(_))) {
        let work = work.take().unwrap();
        work.abort();
        let _ = work.await;
    }
    drop(child.stdin.take());
    let joined = match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
        Ok(status) => status.unwrap(),
        Err(_) => {
            child.start_kill().unwrap();
            let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .expect("owned lease holder kill requested but joining deadline expired")
                .unwrap();
            panic!("owned lease holder exceeded its deadline and was killed/joined: {status}");
        }
    };
    assert!(
        matches!(ready, Ok(Ok(true))),
        "owned lease holder never established its lock: {ready:?}"
    );
    assert!(joined.success(), "owned lease holder failed: {joined}");
    outcome
        .unwrap()
        .expect("shared-config scenario timed out; task was joined")
        .unwrap();
}

#[tokio::test]
async fn another_process_live_lease_preserves_config_for_every_mutating_entry_point() {
    fixture(|f| async move {
        let mut setup = SshEngine::open_with_endpoint(f.root.clone(), f.endpoint.clone()).unwrap();
        let saved = save(&mut setup, &f.owner, "Shared saved shell").await;
        let before = std::fs::read(f.root.join("config.json")).unwrap();
        let root = f.root.clone();
        let owner = f.owner.clone();
        let endpoint = f.endpoint.clone();
        let expected = saved.clone();
        with_held_service(root.clone(), owner.clone(), saved.id.clone(), async move {
            let mut contender = SshEngine::open_with_endpoint(root.clone(), endpoint).unwrap();
            contender.set_controlled_host(host(22121, "a1"));
            assert_busy(
                contender
                    .add_or_update_service_owned(
                        &expected.id,
                        "Changed",
                        "127.0.0.1",
                        22121,
                        vec![],
                        owner.clone(),
                    )
                    .await
                    .unwrap_err(),
            );
            assert_busy(
                contender
                    .retarget_services("127.0.0.1", 22121)
                    .await
                    .unwrap_err(),
            );
            assert_busy(
                contender
                    .remove_service_owned(&expected, &owner)
                    .await
                    .unwrap_err(),
            );
            assert_busy(
                contender
                    .start_service_runtime(&expected, &owner)
                    .await
                    .unwrap_err(),
            );
            let report = contender.restore_runtime_publications().await.unwrap();
            assert_eq!(report.skipped.len(), 1);
            assert!(report.skipped[0].contains(&expected.id));
            assert_eq!(std::fs::read(root.join("config.json")).unwrap(), before);
            assert_eq!(SshEngine::open(root).unwrap().services(), &[expected]);
            assert!(
                contender
                    .client()
                    .await
                    .unwrap()
                    .tunnels()
                    .await
                    .unwrap()
                    .is_empty()
            );
        })
        .await;
        // The real child is joined; no file deletion is required to edit again.
        let edited = setup
            .add_or_update_service_owned(
                &saved.id,
                "Changed after release",
                "127.0.0.1",
                22121,
                vec![],
                f.owner,
            )
            .await
            .unwrap();
        assert_eq!(edited.name, "Changed after release");
    })
    .await;
}

#[tokio::test]
async fn start_and_remove_reject_a_stale_reviewed_row_without_changing_saved_intent() {
    fixture(|f| async move {
        let mut engine = SshEngine::open_with_endpoint(f.root.clone(), f.endpoint).unwrap();
        let stale = save(&mut engine, &f.owner, "Reviewed shell").await;
        let current = engine
            .add_or_update_service_owned(
                &stale.id,
                "Updated in another window",
                "127.0.0.1",
                22122,
                vec![],
                f.owner.clone(),
            )
            .await
            .unwrap();
        engine.set_controlled_host(host(22123, "b2"));
        let before = std::fs::read(f.root.join("config.json")).unwrap();
        let start = engine
            .start_service_runtime(&stale, &f.owner)
            .await
            .unwrap_err();
        assert!(matches!(start, Error::Config(message) if message.contains("saved shell changed")));
        let remove = engine
            .remove_service_owned(&stale, &f.owner)
            .await
            .unwrap_err();
        assert!(matches!(remove, Error::Config(message) if message.contains("saved shell")));
        assert_eq!(std::fs::read(f.root.join("config.json")).unwrap(), before);
        assert_eq!(SshEngine::open(f.root).unwrap().services(), &[current]);
        assert!(
            engine
                .client()
                .await
                .unwrap()
                .tunnels()
                .await
                .unwrap()
                .is_empty()
        );
    })
    .await;
}

#[tokio::test]
async fn stopping_without_local_ownership_preserves_another_runtime_with_the_same_id() {
    fixture(|f| async move {
        let mut engine = SshEngine::open_with_endpoint(f.root.clone(), f.endpoint).unwrap();
        let saved = save(&mut engine, &f.owner, "Other runtime").await;
        let client = engine.client().await.unwrap();
        let remote_owner = Arc::new(
            client
                .claim_controlled_tcp_tunnel(&saved.id, &saved.name, "127.0.0.1", host(22124, "c3"))
                .await
                .unwrap(),
        );
        f.direct_leases.lock().unwrap().push(remote_owner.clone());
        let before = client.tunnels().await.unwrap();
        let config_before = std::fs::read(f.root.join("config.json")).unwrap();
        engine.set_controlled_host(host(22125, "d4"));
        engine
            .stop_service_runtime(&saved.id, &f.owner)
            .await
            .unwrap();
        engine
            .stop_service_runtime(&saved.id, &f.owner)
            .await
            .unwrap();
        // This runtime has no process-local or File ownership of the direct SDK
        // publisher. Exact-row Remove must reject before persisting disabled intent.
        assert_busy(
            engine
                .remove_service_owned(&saved, &f.owner)
                .await
                .unwrap_err(),
        );
        let refused = engine
            .start_service_runtime(&saved, &f.owner)
            .await
            .unwrap_err();
        assert!(
            matches!(refused, Error::Centeral(message) if message.contains("publication_owned"))
        );
        let key = (
            f.owner.account_id.clone(),
            f.owner.device_id.clone(),
            saved.id.clone(),
        );
        assert!(
            !RUNTIME_PUBLICATIONS.lock().await.contains_key(&key),
            "a definitive pre-admission refusal must not invent local ownership"
        );
        let released = PublicationLease::try_acquire(
            &f.root,
            (&f.owner.account_id, &f.owner.device_id, &saved.id),
        )
        .expect("a definitive refusal must release its local File lease");
        drop(released);
        assert_eq!(client.tunnels().await.unwrap(), before);
        assert_eq!(
            std::fs::read(f.root.join("config.json")).unwrap(),
            config_before
        );
        assert!(!remote_owner.is_closed());
        remote_owner.close(None).await.unwrap();
        assert!(remote_owner.is_closed());
        assert!(client.tunnels().await.unwrap().is_empty());
        engine
            .start_service_runtime(&saved, &f.owner)
            .await
            .unwrap();
        assert_eq!(client.tunnels().await.unwrap()[0].port, 22125);
        engine
            .stop_service_runtime(&saved.id, &f.owner)
            .await
            .unwrap();
        assert!(client.tunnels().await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test]
async fn post_claim_failure_retains_exact_owner_until_stop_then_allows_a_successor() {
    fixture(|f| async move {
        let mut engine = SshEngine::open_with_endpoint(f.root.clone(), f.endpoint.clone()).unwrap();
        let saved = save(&mut engine, &f.owner, "Retry metadata").await;
        let first_host = host(22126, "e5");
        engine.set_controlled_host(first_host.clone());
        let config_before = std::fs::read(f.root.join("config.json")).unwrap();
        f.reject_record.store(true, Ordering::SeqCst);
        let error = engine.start_service_runtime(&saved, &f.owner).await.unwrap_err();
        assert!(matches!(error, Error::Centeral(message) if message.contains("fixture_metadata_unavailable")));
        assert_eq!(std::fs::read(f.root.join("config.json")).unwrap(), config_before);
        let client = engine.client().await.unwrap();
        let tunnels = client.tunnels().await.unwrap();
        assert_eq!(tunnels.len(), 1);
        assert_eq!(tunnels[0].id, saved.id);
        assert_eq!(tunnels[0].port, first_host.port);
        let key = (f.owner.account_id.clone(), f.owner.device_id.clone(), saved.id.clone());
        {
            let publications = RUNTIME_PUBLICATIONS.lock().await;
            let retained = publications.get(&key).expect("failed metadata must retain its runtime");
            assert!(!retained.confirmed);
            assert!(!retained.runtime_owner.as_ref().unwrap().is_closed());
        }
        let mut competing = SshEngine::open_with_endpoint(f.root.clone(), f.endpoint).unwrap();
        competing.set_controlled_host(host(22127, "f6"));
        assert_busy(competing.start_service_runtime(&saved, &f.owner).await.unwrap_err());
        f.reject_record.store(false, Ordering::SeqCst);
        engine.stop_service_runtime(&saved.id, &f.owner).await.unwrap();
        assert!(!RUNTIME_PUBLICATIONS.lock().await.contains_key(&key));
        assert!(client.tunnels().await.unwrap().is_empty());
        competing.start_service_runtime(&saved, &f.owner).await.unwrap();
        assert_eq!(client.tunnels().await.unwrap()[0].port, 22127);
        competing.stop_service_runtime(&saved.id, &f.owner).await.unwrap();
    }).await;
}

#[cfg(unix)]
#[tokio::test]
async fn saved_config_permissions_survive_normal_save_update_and_remove() {
    use std::os::unix::fs::PermissionsExt;
    fixture(|f| async move {
        let mut engine = SshEngine::open_with_endpoint(f.root.clone(), f.endpoint).unwrap();
        let original = save(&mut engine, &f.owner, "Preserved shell").await;
        let config_path = f.root.join("config.json");
        for mode in [0o600, 0o640, 0o440] {
            std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(mode)).unwrap();
            let saved = save(&mut engine, &f.owner, "Temporary shell").await;
            assert_eq!(
                std::fs::metadata(&config_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o7777,
                mode
            );
            let updated = engine
                .add_or_update_service_owned(
                    &saved.id,
                    "Renamed shell",
                    "127.0.0.1",
                    22121,
                    vec![],
                    f.owner.clone(),
                )
                .await
                .unwrap();
            assert_eq!(
                std::fs::metadata(&config_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o7777,
                mode
            );
            assert_eq!(
                SshEngine::open(f.root.clone()).unwrap().services(),
                &[original.clone(), updated.clone()]
            );
            engine
                .remove_service_owned(&updated, &f.owner)
                .await
                .unwrap();
            assert_eq!(
                std::fs::metadata(&config_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o7777,
                mode
            );
            assert_eq!(
                SshEngine::open(f.root.clone()).unwrap().services(),
                std::slice::from_ref(&original)
            );
            assert!(std::fs::read_dir(&f.root).unwrap().all(|entry| {
                entry
                    .unwrap()
                    .path()
                    .extension()
                    .is_none_or(|extension| extension != "tmp")
            }));
        }
    })
    .await;
}
