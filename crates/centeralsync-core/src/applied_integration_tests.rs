//! Bounded local-IPC integration regressions for interrupted reconciliation.
//! No peer discovery or production Provider is started by this fixture.
use super::*;
use centeral_sdk::protocol::{
    AppRecord, Request, ResourceAccessGrant, ResourceAccessRecord, ResourceKey, ResourceRecord,
    Response, ValueRange,
};
use centeral_sdk::{Handler, Server};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::sync::{Notify, oneshot};

#[derive(Clone)]
struct PausedRead {
    path: String,
    arrived: Arc<Notify>,
    release: Arc<Notify>,
}

#[derive(Clone)]
struct PausedAppend {
    resource_id: String,
    path: String,
    arrived: Arc<Notify>,
    release: Arc<Notify>,
    completed: Arc<Notify>,
}

struct ReleaseReadOnDrop(Arc<Notify>);

impl Drop for ReleaseReadOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

// Copy only the synthetic provider's durable data when modelling a restarted process.
#[derive(Debug, Default, PartialEq, Eq)]
struct ProviderImage {
    resources: BTreeMap<String, ResourceRecord>,
    records: BTreeMap<String, Vec<Vec<u8>>>,
    objects: BTreeMap<(String, String), Vec<u8>>,
}

#[derive(Debug, PartialEq, Eq)]
enum Mutation {
    App,
    Resource,
    Append,
    Put,
}

#[derive(Default)]
struct RemoteState {
    resources: BTreeMap<String, ResourceRecord>,
    records: BTreeMap<String, Vec<Vec<u8>>>,
    objects: BTreeMap<(String, String), Vec<u8>>,
    authored: BTreeMap<String, Vec<EntryRecord>>,
    missing_reads: Vec<(String, String)>,
    requests: usize,
    paused_read: Option<PausedRead>,
    paused_append: Option<PausedAppend>,
    account_id: Option<String>,
    swap_endpoint_on_identity: Option<(PathBuf, Vec<u8>)>,
    fail_registration: bool,
    mutations: Vec<Mutation>,
}

#[derive(Clone, Default)]
struct FakeProvider(Arc<Mutex<RemoteState>>);

impl FakeProvider {
    fn image(&self) -> ProviderImage {
        let s = self.0.lock().unwrap();
        ProviderImage {
            resources: s.resources.clone(),
            records: s.records.clone(),
            objects: s.objects.clone(),
        }
    }

    fn restore(&self, image: &ProviderImage) {
        let mut s = self.0.lock().unwrap();
        s.resources.clone_from(&image.resources);
        s.records.clone_from(&image.records);
        s.objects.clone_from(&image.objects);
    }

    fn publish(&self, set_id: &str, path: &str, entry: &ManifestEntry, bytes: Option<&[u8]>) {
        validate_manifest(&Manifest {
            entries: BTreeMap::from([(path.to_owned(), entry.clone())]),
        })
        .unwrap();
        let mut state = self.0.lock().unwrap();
        if let Some(bytes) = bytes {
            assert!(!entry.deleted);
            assert_eq!(entry.chunks, 1);
            assert_eq!(entry.content_hash, digest(bytes));
            assert_eq!(entry.size, bytes.len() as u64);
            state.objects.insert(
                (files_resource(set_id), chunk_path(path, entry, 0)),
                bytes.to_vec(),
            );
        }
        // A live entry without bytes intentionally models a later missing object.
        state
            .records
            .entry(entries_resource(set_id))
            .or_default()
            .push(
                serde_json::to_vec(&EntryRecord {
                    path: path.to_owned(),
                    entry: entry.clone(),
                })
                .unwrap(),
            );
    }

    fn supply(&self, set_id: &str, path: &str, entry: &ManifestEntry, bytes: &[u8]) {
        assert_eq!(entry.content_hash, digest(bytes));
        assert_eq!(entry.size, bytes.len() as u64);
        assert_eq!(entry.chunks, 1);
        self.0.lock().unwrap().objects.insert(
            (files_resource(set_id), chunk_path(path, entry, 0)),
            bytes.to_vec(),
        );
    }

    fn reduced(&self, set_id: &str) -> Manifest {
        let state = self.0.lock().unwrap();
        let mut manifest = Manifest::default();
        for record in state
            .records
            .get(&entries_resource(set_id))
            .into_iter()
            .flatten()
        {
            apply_record(&mut manifest, record).unwrap();
        }
        validate_manifest(&manifest).unwrap();
        manifest
    }

    fn authored_len(&self, set_id: &str) -> usize {
        self.0
            .lock()
            .unwrap()
            .authored
            .get(&entries_resource(set_id))
            .map_or(0, Vec::len)
    }

    fn assert_missing(&self, set_id: &str, path: &str, entry: &ManifestEntry) {
        assert_eq!(
            self.0.lock().unwrap().missing_reads,
            vec![(files_resource(set_id), chunk_path(path, entry, 0))],
        );
    }
}

fn rejected(message: impl Into<String>) -> Response {
    Response::Error {
        code: "fixture_contract".into(),
        message: message.into(),
    }
}

impl Handler for FakeProvider {
    async fn handle(&self, app_id: &str, request: Request) -> Response {
        if app_id != APP_ID {
            return rejected("unexpected application");
        }
        // Only the selected second manifest entry is rejected. The first entry
        // must have crossed the real append handler before this gate is reached.
        let paused_append = {
            let state = self.0.lock().unwrap();
            state
                .paused_append
                .as_ref()
                .filter(|paused| {
                    matches!(&request, Request::LogAppend { resource_id, block }
                    if resource_id == &paused.resource_id
                        && serde_json::from_slice::<EntryRecord>(block)
                            .is_ok_and(|record| record.path == paused.path))
                })
                .cloned()
        };
        if let Some(paused) = paused_append {
            paused.arrived.notify_one();
            paused.release.notified().await;
            paused.completed.notify_one();
            return rejected("selected append unavailable after first publication");
        }
        // Clone only the selected gate while locked; no MutexGuard crosses await.
        let paused = {
            let state = self.0.lock().unwrap();
            state.paused_read.as_ref().filter(|paused| {
                matches!(&request, Request::FileGet { path, .. } if path == &paused.path)
            }).cloned()
        };
        if let Some(paused) = paused {
            paused.arrived.notify_one();
            paused.release.notified().await;
        }
        let mut state = self.0.lock().unwrap();
        state.requests += 1;
        if state.requests > 512 {
            return rejected("bounded fixture request limit exceeded");
        }
        let mutation = match &request {
            Request::RegisterApp(_) => Some(Mutation::App),
            Request::RegisterResource(_) => Some(Mutation::Resource),
            Request::LogAppend { .. } => Some(Mutation::Append),
            Request::FilePut { .. } => Some(Mutation::Put),
            _ => None,
        };
        if let Some(mutation) = mutation {
            state.mutations.push(mutation);
        }
        match request {
            Request::Ping => Response::Pong,
            Request::GetIdentity => {
                if let Some((path, bytes)) = state.swap_endpoint_on_identity.take() {
                    std::fs::write(path, bytes).unwrap();
                }
                Response::Identity {
                    public_key: state.account_id.clone().unwrap_or_else(|| "a".repeat(64)),
                    connection_policy: Default::default(),
                }
            }
            Request::RegisterApp(_) if state.fail_registration => {
                rejected("registration unavailable after authentication")
            }
            Request::ListResources => {
                Response::Resources(state.resources.values().cloned().collect())
            }
            Request::GetResourceAccess {
                resource_id,
                expected_public_key,
            } => {
                let Some(record) = state.resources.get(&resource_id) else {
                    return rejected("unknown resource access query");
                };
                if record.public_key != expected_public_key {
                    return rejected("resource access identity changed");
                }
                Response::ResourceAccess(ResourceAccessRecord {
                    key: record.key.clone(),
                    public_key: record.public_key.clone(),
                    can_read: true,
                    can_write: true,
                    grants: vec![ResourceAccessGrant::LocalOwner { can_write: true }],
                })
            }
            Request::RegisterApp(registration) => Response::App(AppRecord {
                id: app_id.into(),
                display_name: registration.display_name,
                protocols: registration.protocols,
            }),
            Request::RegisterResource(registration) => {
                let record = ResourceRecord {
                    key: ResourceKey {
                        app_id: app_id.into(),
                        resource_id: registration.id.clone(),
                    },
                    display_name: registration.display_name,
                    kind: registration.kind,
                    public_key: "a".repeat(64),
                    metadata: registration.metadata,
                };
                state.resources.insert(registration.id, record.clone());
                Response::Resource(record)
            }
            Request::ListGroups => Response::Groups(Vec::new()),
            Request::KvGetSnapshotRange { resource_id, .. } => {
                if state
                    .resources
                    .get(&resource_id)
                    .is_none_or(|r| r.kind != ResourceKind::KeyValue)
                {
                    return rejected("legacy manifest used the wrong resource");
                }
                Response::ValueRange(ValueRange {
                    value: None,
                    content_hash: None,
                    total_size: 0,
                })
            }
            Request::LogRead {
                resource_id,
                start,
                limit,
            } => {
                if state
                    .resources
                    .get(&resource_id)
                    .is_none_or(|r| r.kind != ResourceKind::AppendOnlyLog)
                    || limit != 8
                {
                    return rejected("log read used the wrong resource or page size");
                }
                let records = state.records.entry(resource_id).or_default();
                let Ok(start) = usize::try_from(start) else {
                    return rejected("invalid log cursor");
                };
                if start > records.len() {
                    return rejected("log cursor exceeds the resource");
                }
                Response::Blocks(
                    records
                        .iter()
                        .skip(start)
                        .take(limit as usize)
                        .cloned()
                        .collect(),
                )
            }
            Request::LogAppend { resource_id, block } => {
                if state
                    .resources
                    .get(&resource_id)
                    .is_none_or(|r| r.kind != ResourceKind::AppendOnlyLog)
                {
                    return rejected("log append used the wrong resource");
                }
                let mut manifest = Manifest::default();
                for record in state.records.get(&resource_id).into_iter().flatten() {
                    if let Err(error) = apply_record(&mut manifest, record) {
                        return rejected(error.to_string());
                    }
                }
                if let Err(error) =
                    apply_record(&mut manifest, &block).and_then(|()| validate_manifest(&manifest))
                {
                    return rejected(error.to_string());
                }
                let record: EntryRecord = match serde_json::from_slice(&block) {
                    Ok(record) => record,
                    Err(error) => return rejected(error.to_string()),
                };
                state
                    .authored
                    .entry(resource_id.clone())
                    .or_default()
                    .push(record);
                state.records.entry(resource_id).or_default().push(block);
                Response::Applied
            }
            Request::FilePut {
                resource_id,
                path,
                bytes,
            } => {
                if state
                    .resources
                    .get(&resource_id)
                    .is_none_or(|r| r.kind != ResourceKind::Hyperdrive)
                    || bytes.len() > CHUNK_SIZE
                {
                    return rejected("file write used the wrong resource or exceeded one chunk");
                }
                state.objects.insert((resource_id, path), bytes);
                Response::Applied
            }
            Request::FileGet { resource_id, path } => {
                if state
                    .resources
                    .get(&resource_id)
                    .is_none_or(|r| r.kind != ResourceKind::Hyperdrive)
                {
                    return rejected("file read used the wrong resource");
                }
                let key = (resource_id, path);
                let bytes = state.objects.get(&key).cloned();
                if bytes.is_none() {
                    state.missing_reads.push(key);
                }
                Response::Value(bytes)
            }
            other => rejected(format!("unexpected local request: {other:?}")),
        }
    }
}

struct Fixture {
    config: tempfile::TempDir,
    folder: tempfile::TempDir,
    endpoint: PathBuf,
    remote: FakeProvider,
}

impl Fixture {
    fn open(&self) -> SyncEngine {
        SyncEngine::open_with_endpoint(
            self.config.path().canonicalize().unwrap(),
            self.endpoint.clone(),
        )
        .unwrap()
    }

    fn write_at(&self, path: &str, bytes: &[u8], modified_ms: u64) {
        let path = self.folder.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(modified_ms)),
            )
            .unwrap();
    }

    async fn seed(&self, files: &[(&str, &[u8])]) -> (SyncEngine, SyncSet, Manifest) {
        for (path, bytes) in files {
            self.write_at(path, bytes, 10);
        }
        let mut engine = self.open();
        let set = engine
            .add_set_for_account(
                &"a".repeat(64),
                "retry fixture",
                self.folder.path().canonicalize().unwrap(),
                Vec::new(),
            )
            .await
            .unwrap();
        assert_eq!(engine.sync(&set.id).await.unwrap().uploaded, files.len());
        let baseline = engine.load_manifest(&set.id).unwrap();
        assert!(
            baseline
                .entries
                .values()
                .all(|entry| entry.modified_ms <= 10)
        );
        (engine, set, baseline)
    }

    fn assert_retained(&self, engine: &SyncEngine, set_id: &str, originals: &[&[u8]]) {
        let set = engine.sets().iter().find(|set| set.id == set_id).unwrap();
        let retained = set
            .preserved_copies
            .iter()
            .map(|path| {
                std::fs::read(self.folder.path().join(path))
                    .expect("every reported retained copy must remain reachable")
            })
            .collect::<Vec<_>>();
        for original in originals {
            assert!(
                retained.iter().any(|bytes| bytes.as_slice() == *original),
                "an original was not retained"
            );
        }
    }
}

struct ScenarioProgress {
    files: usize,
    stage: Arc<Mutex<&'static str>>,
}

async fn with_provider<F, Fut>(scenario: F)
where
    F: FnOnce(Fixture) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    with_provider_timeout(Duration::from_secs(30), None, scenario).await;
}

async fn with_provider_timeout<F, Fut>(
    scenario_timeout: Duration,
    progress: Option<ScenarioProgress>,
    scenario: F,
) where
    F: FnOnce(Fixture) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let endpoint_dir = tempfile::tempdir().unwrap();
    let endpoint = endpoint_dir
        .path()
        .canonicalize()
        .unwrap()
        .join("endpoint.json");
    let remote = FakeProvider::default();
    let server = tokio::time::timeout(
        Duration::from_secs(5),
        Server::bind(&endpoint, remote.clone()),
    )
    .await
    .expect("local server bind timed out")
    .unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let mut server_task = tokio::spawn(server.run_until(async move {
        let _ = stopped.await;
    }));
    let fixture = Fixture {
        config: tempfile::tempdir().unwrap(),
        folder: tempfile::tempdir().unwrap(),
        endpoint,
        remote,
    };
    // Scenario panics are observed as JoinError so the server is still shut down
    // and joined before the test reports its failure.
    let mut scenario_task = tokio::spawn(scenario(fixture));
    let scenario_started = std::time::Instant::now();
    let outcome = tokio::time::timeout(scenario_timeout, &mut scenario_task).await;
    let scenario_elapsed = scenario_started.elapsed();
    if outcome.is_err() {
        scenario_task.abort();
        let _ = tokio::time::timeout(Duration::from_secs(5), &mut scenario_task)
            .await
            .expect("cancelled scenario did not stop");
    }
    let _ = stop.send(());
    let shutdown = tokio::time::timeout(Duration::from_secs(5), &mut server_task).await;
    if shutdown.is_err() {
        server_task.abort();
        let _ = tokio::time::timeout(Duration::from_secs(5), &mut server_task)
            .await
            .expect("cancelled local server did not stop");
    }
    shutdown
        .expect("local server shutdown timed out")
        .unwrap()
        .unwrap();
    if let Some(progress) = progress {
        let stage = *progress.stage.lock().unwrap();
        eprintln!(
            "backup scenario: files={}, stage={stage}, elapsed={:.3}s, budget={:.0}s",
            progress.files,
            scenario_elapsed.as_secs_f64(),
            scenario_timeout.as_secs_f64(),
        );
        if let Err(error) = &outcome {
            panic!(
                "sync scenario timed out: {error:?}; files={}, stage={stage}, elapsed={:.3}s, budget={:.0}s",
                progress.files,
                scenario_elapsed.as_secs_f64(),
                scenario_timeout.as_secs_f64(),
            );
        }
    }
    outcome.expect("sync scenario timed out").unwrap();
}

fn live(bytes: &[u8], modified_ms: u64) -> ManifestEntry {
    let hash = digest(bytes);
    ManifestEntry {
        content_hash: hash.clone(),
        size: bytes.len() as u64,
        modified_ms,
        deleted: false,
        origin: "a".into(),
        chunks: 1,
        object_key: Some(format!("{hash}-{CHUNK_SIZE}")),
    }
}

fn deleted(modified_ms: u64) -> ManifestEntry {
    ManifestEntry {
        content_hash: String::new(),
        size: 0,
        modified_ms,
        deleted: true,
        origin: "a".into(),
        chunks: 0,
        object_key: None,
    }
}

fn assert_later_missing(error: Error, path: &str) {
    assert!(matches!(&error, Error::FolderContentUnavailable { path: missing } if missing == path));
    assert_eq!(
        error.to_string(),
        format!(
            "The folder lists {path}, but its contents aren't available on this device. Sync again later."
        )
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn nested_download_requires_durable_parent_entries_on_creation_and_retry() {
    with_provider(|fixture| async move {
        const PATH: &str = "a/b/file.txt";
        const CONTENTS: &[u8] = b"remote nested file";
        let (_, set, baseline) = fixture.seed(&[]).await;
        let entry = live(CONTENTS, 20);
        fixture
            .remote
            .publish(&set.id, PATH, &entry, Some(CONTENTS));
        let baseline_path = fixture
            .config
            .path()
            .join("state")
            .join(format!("{}.json", set.id));
        let baseline_bytes = std::fs::read(&baseline_path).unwrap();
        let root =
            storage::directory(&fixture.folder.path().canonicalize().unwrap(), false).unwrap();
        let failure = storage::directory_sync_fault::Failure::start(&root).unwrap();
        for attempt in 1..=2 {
            let mut engine = fixture.open();
            let error = engine.sync(&set.id).await.unwrap_err();
            assert!(
                matches!(&error, Error::Io(source)
                    if source.kind() == std::io::ErrorKind::Other
                        && source.to_string() == storage::directory_sync_fault::MESSAGE),
                "{error}"
            );
            assert_eq!(failure.hits(), attempt);
            // The second attempt encounters the same visible, uncommitted child.
            assert!(fixture.folder.path().join("a").is_dir());
            assert!(!fixture.folder.path().join("a/b").exists());
            assert!(!fixture.folder.path().join(PATH).exists());
            assert_eq!(std::fs::read(&baseline_path).unwrap(), baseline_bytes);
            assert_eq!(engine.load_manifest(&set.id).unwrap(), baseline);
            assert!(!applied::has_pending(&engine.state_dir().unwrap(), &set.id).unwrap());
        }
        drop(failure);

        let mut engine = fixture.open();
        assert_eq!(engine.sync(&set.id).await.unwrap().downloaded, 1);
        drop(engine);
        let reopened = fixture.open();
        assert_eq!(
            std::fs::read(fixture.folder.path().join(PATH)).unwrap(),
            CONTENTS
        );
        assert_eq!(
            reopened.load_manifest(&set.id).unwrap().entries.get(PATH),
            Some(&entry)
        );
        assert_eq!(
            fixture.remote.reduced(&set.id).entries.get(PATH),
            Some(&entry)
        );
        assert_eq!(fixture.remote.authored_len(&set.id), 0);
    })
    .await;
}

#[tokio::test]
async fn partial_upload_publication_preserves_later_local_delete_and_revert() {
    for revert in [false, true] {
        for cancel in [false, true] {
            with_provider(move |fixture| async move {
                let initial = if revert {
                    vec![("a.txt", b"original a".as_slice())]
                } else {
                    Vec::new()
                };
                let (mut engine, set, baseline) = fixture.seed(&initial).await;
                fixture.write_at("a.txt", b"first published a edit", 20);
                fixture.write_at("b.txt", b"unmodified sibling b", 30);
                let authored_before = fixture.remote.authored_len(&set.id);
                let config_before = std::fs::read(fixture.config.path().join("config.json")).unwrap();
                let paused = PausedAppend {
                    resource_id: entries_resource(&set.id),
                    path: "b.txt".into(),
                    arrived: Arc::new(Notify::new()),
                    release: Arc::new(Notify::new()),
                    completed: Arc::new(Notify::new()),
                };
                // The existing guard also releases this request if an assertion
                // panics; with_provider then observes server shutdown and join.
                let release_on_drop = ReleaseReadOnDrop(paused.release.clone());
                fixture.remote.0.lock().unwrap().paused_append = Some(paused.clone());
                let mut pending = Box::pin(engine.sync(&set.id));
                tokio::select! {
                    gate = tokio::time::timeout(Duration::from_secs(5), paused.arrived.notified()) => {
                        gate.expect("second append did not reach its gate");
                    }
                    _ = &mut pending => panic!("sync finished before the second append gate"),
                }
                let published = fixture.remote.reduced(&set.id);
                assert_eq!(published.entries.len(), 1);
                let published_a = published.entries["a.txt"].clone();
                assert_eq!(published_a.content_hash, digest(b"first published a edit"));
                assert_eq!(fixture.remote.authored_len(&set.id), authored_before + 1);
                assert!(!published.entries.contains_key("b.txt"));
                // Inspect the real journal written before remote publication.
                let journal_path = fixture.config.path().join("state").join(format!("applied-{}.json", set.id));
                let journal = applied::decoded_journal_for_test(&std::fs::read(&journal_path).unwrap()).unwrap();
                assert!(journal["applied"].as_object().unwrap().is_empty());
                assert!(journal["pending"].is_null());
                let observed_a: ManifestEntry = serde_json::from_value(journal["observations"]["a.txt"]["entry"].clone()).unwrap();
                let observed_b: ManifestEntry = serde_json::from_value(journal["observations"]["b.txt"]["entry"].clone()).unwrap();
                assert_eq!(observed_a, published_a);
                assert_eq!(observed_b.content_hash, digest(b"unmodified sibling b"));
                assert_eq!(journal["observations"]["a.txt"]["before"], serde_json::to_value(baseline.entries.get("a.txt")).unwrap());
                assert!(journal["observations"]["b.txt"]["before"].is_null());
                if cancel {
                    drop(pending);
                    paused.release.notify_one();
                } else {
                    paused.release.notify_one();
                    let result = tokio::time::timeout(Duration::from_secs(5), &mut pending)
                        .await.expect("failed append did not settle");
                    drop(pending);
                    assert!(result.unwrap_err().to_string().contains("selected append unavailable"));
                }
                tokio::time::timeout(Duration::from_secs(5), paused.completed.notified())
                    .await.expect("selected append handler did not finish");
                fixture.remote.0.lock().unwrap().paused_append = None;
                drop(release_on_drop);
                assert_eq!(fixture.remote.authored_len(&set.id), authored_before + 1);
                assert_eq!(engine.load_manifest(&set.id).unwrap(), baseline);
                assert_eq!(std::fs::read(fixture.config.path().join("config.json")).unwrap(), config_before);
                drop(engine);

                if revert {
                    // Revert both bytes and timestamp to the original baseline.
                    // The retained outgoing revision, not wall-clock luck, must
                    // make this a newer local intent than the published edit.
                    fixture.write_at("a.txt", b"original a", 10);
                } else {
                    std::fs::remove_file(fixture.folder.path().join("a.txt")).unwrap();
                }
                let mut reopened = fixture.open();
                let report = reopened.sync(&set.id).await.unwrap();
                assert_eq!(report.downloaded, 0);
                assert_eq!(report.deleted_local, 0);
                assert_eq!(report.uploaded, if revert { 2 } else { 1 });
                assert_eq!(report.deleted_remote, usize::from(!revert));
                assert!(report.preserved_local.is_empty());
                let saved = reopened.load_manifest(&set.id).unwrap();
                let current_a = &saved.entries["a.txt"];
                assert_eq!(current_a.origin, reopened.config.device_id);
                assert!(current_a.modified_ms > published_a.modified_ms);
                assert_eq!(current_a.deleted, !revert);
                if revert {
                    assert_eq!(current_a.content_hash, digest(b"original a"));
                    assert_eq!(std::fs::read(fixture.folder.path().join("a.txt")).unwrap(), b"original a");
                } else {
                    assert!(!fixture.folder.path().join("a.txt").exists());
                }
                assert_eq!(saved.entries["b.txt"], observed_b);
                assert_eq!(std::fs::read(fixture.folder.path().join("b.txt")).unwrap(), b"unmodified sibling b");
                assert_eq!(fixture.remote.reduced(&set.id), saved);
                assert_eq!(fixture.remote.authored_len(&set.id), authored_before + 3);
                // Immutable uploaded bytes stay available despite the tombstone
                // or reversion; this fix must not garbage-collect old payloads.
                assert_eq!(fixture.remote.0.lock().unwrap().objects.get(&(files_resource(&set.id), chunk_path("a.txt", &published_a, 0))).unwrap(), b"first published a edit");
                assert!(!journal_path.exists());
                assert_eq!(reopened.sync(&set.id).await.unwrap(), SyncReport::default());
                assert_eq!(fixture.remote.authored_len(&set.id), authored_before + 3);
            }).await;
        }
    }
}

#[tokio::test]
async fn partial_remote_deletion_does_not_erase_later_remote_recreation() {
    with_provider(|fixture| async move {
        let (mut engine, set, baseline) = fixture.seed(&[("a.txt", b"original a")]).await;
        let missing = live(b"distinct later b payload", 20);
        fixture.remote.publish(&set.id, "a.txt", &deleted(20), None);
        fixture.remote.publish(&set.id, "b.txt", &missing, None);
        let authored_before = fixture.remote.authored_len(&set.id);

        assert_later_missing(engine.sync(&set.id).await.unwrap_err(), "b.txt");
        fixture.remote.assert_missing(&set.id, "b.txt", &missing);
        assert!(!fixture.folder.path().join("a.txt").exists());
        assert_eq!(engine.load_manifest(&set.id).unwrap(), baseline);
        fixture.assert_retained(&engine, &set.id, &[b"original a"]);
        drop(engine);

        let recreated = live(b"remote recreated a", 30);
        fixture
            .remote
            .publish(&set.id, "a.txt", &recreated, Some(b"remote recreated a"));
        fixture
            .remote
            .supply(&set.id, "b.txt", &missing, b"distinct later b payload");
        let mut reopened = fixture.open();
        assert_eq!(reopened.sync(&set.id).await.unwrap().downloaded, 2);
        assert_eq!(
            std::fs::read(fixture.folder.path().join("a.txt")).unwrap(),
            b"remote recreated a"
        );
        assert_eq!(
            reopened.load_manifest(&set.id).unwrap().entries["a.txt"],
            recreated
        );
        assert_eq!(fixture.remote.reduced(&set.id).entries["a.txt"], recreated);
        assert_eq!(
            fixture.remote.authored_len(&set.id),
            authored_before,
            "retry invented a local revision"
        );
        fixture.assert_retained(&reopened, &set.id, &[b"original a"]);
        assert_eq!(reopened.sync(&set.id).await.unwrap(), SyncReport::default());
    })
    .await;
}

async fn local_change_after_download(fixture: Fixture, remove: bool) {
    let (mut engine, set, baseline) = fixture.seed(&[("a.txt", b"original a")]).await;
    let incoming = live(b"remote replacement a", 20);
    let missing = live(b"distinct later b payload", 20);
    assert_ne!(incoming.content_hash, missing.content_hash);
    fixture
        .remote
        .publish(&set.id, "a.txt", &incoming, Some(b"remote replacement a"));
    fixture.remote.publish(&set.id, "b.txt", &missing, None);

    assert_later_missing(engine.sync(&set.id).await.unwrap_err(), "b.txt");
    fixture.remote.assert_missing(&set.id, "b.txt", &missing);
    assert_eq!(
        std::fs::read(fixture.folder.path().join("a.txt")).unwrap(),
        b"remote replacement a"
    );
    assert_eq!(engine.load_manifest(&set.id).unwrap(), baseline);
    fixture.assert_retained(&engine, &set.id, &[b"original a"]);
    drop(engine);

    if remove {
        std::fs::remove_file(fixture.folder.path().join("a.txt")).unwrap();
    } else {
        fixture.write_at("a.txt", b"actual later local edit", 40);
    }
    fixture
        .remote
        .supply(&set.id, "b.txt", &missing, b"distinct later b payload");
    let mut reopened = fixture.open();
    fixture.assert_retained(&reopened, &set.id, &[b"original a"]);
    let report = reopened.sync(&set.id).await.unwrap();
    let saved = reopened.load_manifest(&set.id).unwrap();
    let current = &saved.entries["a.txt"];
    assert_eq!(current.origin, reopened.config.device_id);
    assert!(current.modified_ms > incoming.modified_ms);
    assert_eq!(current.deleted, remove);
    if remove {
        assert!(!fixture.folder.path().join("a.txt").exists());
        assert_eq!(report.deleted_remote, 1);
    } else {
        assert_eq!(current.content_hash, digest(b"actual later local edit"));
        assert_eq!(report.uploaded, 1);
        assert_eq!(
            std::fs::read(fixture.folder.path().join("a.txt")).unwrap(),
            b"actual later local edit"
        );
    }
    assert_eq!(fixture.remote.reduced(&set.id).entries["a.txt"], *current);
    fixture.assert_retained(&reopened, &set.id, &[b"original a"]);
    assert_eq!(reopened.sync(&set.id).await.unwrap(), SyncReport::default());
}

#[tokio::test]
async fn partial_remote_download_keeps_later_local_edit_as_local_change() {
    with_provider(|fixture| local_change_after_download(fixture, false)).await;
}

#[tokio::test]
async fn partial_remote_download_keeps_later_local_deletion_as_local_change() {
    with_provider(|fixture| local_change_after_download(fixture, true)).await;
}

#[tokio::test]
async fn nested_recase_retry_preserves_remote_revisions_and_recovery_paths() {
    with_provider(|fixture| async move {
        let (mut engine, set, baseline) = fixture
            .seed(&[
                ("Docs/Nested/a.txt", b"original removed child"),
                ("Docs/Nested/b.txt", b"original renamed child"),
            ])
            .await;
        let incoming = live(b"changed renamed child", 20);
        let missing = live(b"distinct final missing object", 20);
        fixture
            .remote
            .publish(&set.id, "Docs/Nested/a.txt", &deleted(20), None);
        fixture
            .remote
            .publish(&set.id, "Docs/Nested/b.txt", &deleted(20), None);
        fixture.remote.publish(
            &set.id,
            "docs/nested/b.txt",
            &incoming,
            Some(b"changed renamed child"),
        );
        fixture.remote.publish(&set.id, "zz.txt", &missing, None);
        let authored_before = fixture.remote.authored_len(&set.id);

        assert_later_missing(engine.sync(&set.id).await.unwrap_err(), "zz.txt");
        fixture.remote.assert_missing(&set.id, "zz.txt", &missing);
        let root =
            storage::directory(&fixture.folder.path().canonicalize().unwrap(), false).unwrap();
        let scan = scan_directory(&root, "b").unwrap();
        assert_eq!(
            scan.entries.keys().cloned().collect::<Vec<_>>(),
            vec!["docs/nested/b.txt"]
        );
        assert_eq!(
            std::fs::read(fixture.folder.path().join("docs/nested/b.txt")).unwrap(),
            b"changed renamed child"
        );
        assert_eq!(engine.load_manifest(&set.id).unwrap(), baseline);
        fixture.assert_retained(
            &engine,
            &set.id,
            &[b"original removed child", b"original renamed child"],
        );
        drop(root);
        drop(engine);

        let recreation = live(b"remote recreation under new spelling", 30);
        let next = live(b"newer remote renamed child", 30);
        fixture.remote.publish(
            &set.id,
            "docs/nested/a.txt",
            &recreation,
            Some(b"remote recreation under new spelling"),
        );
        fixture.remote.publish(
            &set.id,
            "docs/nested/b.txt",
            &next,
            Some(b"newer remote renamed child"),
        );
        fixture.remote.supply(
            &set.id,
            "zz.txt",
            &missing,
            b"distinct final missing object",
        );
        let mut reopened = fixture.open();
        reopened.sync(&set.id).await.unwrap();
        let saved = reopened.load_manifest(&set.id).unwrap();
        assert_eq!(saved.entries["docs/nested/a.txt"], recreation);
        assert_eq!(saved.entries["docs/nested/b.txt"], next);
        assert!(saved.entries["Docs/Nested/a.txt"].deleted);
        assert!(saved.entries["Docs/Nested/b.txt"].deleted);
        assert_eq!(
            fixture.remote.authored_len(&set.id),
            authored_before,
            "recase retry invented a local path or revision"
        );
        fixture.assert_retained(
            &reopened,
            &set.id,
            &[
                b"original removed child",
                b"original renamed child",
                b"changed renamed child",
            ],
        );
        assert_eq!(reopened.sync(&set.id).await.unwrap(), SyncReport::default());
    })
    .await;
}

#[tokio::test]
async fn local_deletion_revision_survives_failed_retries_and_remote_recreation() {
    with_provider(|fixture| async move {
        fn observed(fixture: &Fixture, set_id: &str) -> ManifestEntry {
            // Read what the real failed sync persisted. Never manufacture a journal.
            let journal = applied::decoded_journal_for_test(
                &std::fs::read(
                    fixture
                        .config
                        .path()
                        .join("state")
                        .join(format!("applied-{set_id}.json")),
                )
                .unwrap(),
            )
            .unwrap();
            assert!(
                journal["applied"].as_object().unwrap().is_empty(),
                "observing a user deletion must not claim an applied remote mutation"
            );
            assert!(journal["pending"].is_null());
            serde_json::from_value(journal["observations"]["a.txt"]["entry"].clone()).unwrap()
        }

        let (mut engine, set, baseline) = fixture.seed(&[("a.txt", b"original a")]).await;
        std::fs::remove_file(fixture.folder.path().join("a.txt")).unwrap();
        let missing = live(b"distinct later b payload", 20);
        fixture.remote.publish(&set.id, "b.txt", &missing, None);
        let authored_before = fixture.remote.authored_len(&set.id);

        assert_later_missing(engine.sync(&set.id).await.unwrap_err(), "b.txt");
        fixture.remote.assert_missing(&set.id, "b.txt", &missing);
        let first = observed(&fixture, &set.id);
        assert!(first.deleted);
        assert_eq!(first.origin, engine.config.device_id);
        assert!(first.modified_ms > baseline.entries["a.txt"].modified_ms);
        assert_eq!(engine.load_manifest(&set.id).unwrap(), baseline);
        assert_eq!(fixture.remote.authored_len(&set.id), authored_before);
        drop(engine);

        let mut reopened = fixture.open();
        assert_later_missing(reopened.sync(&set.id).await.unwrap_err(), "b.txt");
        assert_eq!(
            observed(&fixture, &set.id),
            first,
            "a retry minted a later deletion revision"
        );
        assert_eq!(reopened.load_manifest(&set.id).unwrap(), baseline);
        assert_eq!(fixture.remote.authored_len(&set.id), authored_before);
        assert_eq!(
            fixture.remote.0.lock().unwrap().missing_reads,
            vec![
                (files_resource(&set.id), chunk_path("b.txt", &missing, 0)),
                (files_resource(&set.id), chunk_path("b.txt", &missing, 0)),
            ]
        );
        drop(reopened);

        // Ordering follows the persisted first observation, with no clock sleep.
        // The direct observation unit test separately advances now from 20 to 40.
        let recreated = live(
            b"remote after observed local deletion",
            first.modified_ms.checked_add(1).unwrap(),
        );
        fixture.remote.publish(
            &set.id,
            "a.txt",
            &recreated,
            Some(b"remote after observed local deletion"),
        );
        fixture
            .remote
            .supply(&set.id, "b.txt", &missing, b"distinct later b payload");
        let mut reopened = fixture.open();
        assert_eq!(reopened.sync(&set.id).await.unwrap().downloaded, 2);
        assert_eq!(
            reopened.load_manifest(&set.id).unwrap().entries["a.txt"],
            recreated
        );
        assert_eq!(fixture.remote.reduced(&set.id).entries["a.txt"], recreated);
        assert_eq!(
            std::fs::read(fixture.folder.path().join("a.txt")).unwrap(),
            b"remote after observed local deletion"
        );
        assert_eq!(fixture.remote.authored_len(&set.id), authored_before);
        assert!(
            !fixture
                .config
                .path()
                .join("state")
                .join(format!("applied-{}.json", set.id))
                .exists()
        );
        assert_eq!(reopened.sync(&set.id).await.unwrap(), SyncReport::default());
    })
    .await;
}

#[tokio::test]
async fn recovered_copy_listing_is_durable_before_connection_failure() {
    with_provider(|fixture| async move {
        fixture.remote.0.lock().unwrap().fail_registration = true;
    let config = tempfile::tempdir().unwrap();
    let folder = tempfile::tempdir().unwrap();
    let config_path = config.path().canonicalize().unwrap();
    let folder_path = folder.path().canonicalize().unwrap();
    let endpoint = fixture.endpoint.clone();
    let mut engine = SyncEngine::open_with_endpoint(config_path.clone(), endpoint.clone()).unwrap();
    let set = engine
        .add_set("recovery fixture", folder_path.clone(), Vec::new())
        .unwrap();
    engine.config.sets[0].account_id = Some("a".repeat(64));
    engine.persist_config().unwrap();
    std::fs::write(folder_path.join("a.txt"), b"original").unwrap();
    std::fs::write(folder_path.join("b.txt"), b"second original").unwrap();
    let baseline = Manifest {
        entries: BTreeMap::from([
            ("a.txt".into(), live(b"original", 10)),
            ("b.txt".into(), live(b"second original", 10)),
        ]),
    };
    engine.save_manifest(&set.id, &baseline).unwrap();
    let root = storage::directory(&folder_path, false).unwrap();
    let mut progress =
        applied::Progress::open(&engine.state_dir().unwrap(), &set.id, &root, &baseline).unwrap();
    progress
        .begin(
            &root,
            "a.txt",
            "a.txt",
            baseline.entries.get("a.txt"),
            &deleted(20),
            None,
        )
        .unwrap();
    let claim =
        storage::claim_with(&root, "a.txt", "", false, |claim| progress.backup(claim)).unwrap();
    progress.commit().unwrap();
    let index = engine
        .config
        .sets
        .iter()
        .position(|item| item.id == set.id)
        .unwrap();
    engine.config.sets[index].preserved_copies =
        vec![claim.location.clone(), claim.location.clone()];
    engine.persist_config().unwrap();
    progress
        .begin(
            &root,
            "b.txt",
            "b.txt",
            baseline.entries.get("b.txt"),
            &deleted(20),
            None,
        )
        .unwrap();
    let second_claim =
        storage::claim_with(&root, "b.txt", "", false, |claim| progress.backup(claim)).unwrap();
    drop(progress); // Second rename happened; its commit/config publication did not.
    drop(engine);

    let config_bytes = std::fs::read(config_path.join("config.json")).unwrap();
    let log_path = config_path
        .join("state")
        .join(format!("applied-{}.json", set.id));
    let log_bytes = std::fs::read(&log_path).unwrap();
    let writes = storage::durability_writes::Recorder::start();
    let mut reopened =
        SyncEngine::open_with_endpoint(config_path.clone(), endpoint.clone()).unwrap();
    assert_eq!(writes.bytes(), 0);
    drop(writes);
    assert_eq!(
        reopened.sets()[0].preserved_copies,
        vec![claim.location.clone(), claim.location.clone()],
        "a pre-rename Backup witness alone must not confirm a retained copy"
    );
    assert_eq!(
        std::fs::read(config_path.join("config.json")).unwrap(),
        config_bytes
    );
    assert_eq!(std::fs::read(&log_path).unwrap(), log_bytes);
    let outcome = tokio::time::timeout(Duration::from_secs(5), reopened.sync(&set.id))
        .await
        .expect("authenticated recovery did not finish");
    assert!(matches!(outcome, Err(Error::Centeral(ref message)) if message.contains("registration unavailable after authentication")));
    drop(reopened);
    let saved = SyncEngine::open_with_endpoint(config_path, endpoint).unwrap();
    let recovered = saved.sets().iter().find(|item| item.id == set.id).unwrap();
    assert_eq!(
        recovered.preserved_copies,
        vec![
            claim.location.clone(),
            claim.location.clone(),
            second_claim.location.clone()
        ]
    );
    assert_eq!(
        std::fs::read(folder_path.join(&claim.location)).unwrap(),
        b"original"
    );
    assert_eq!(
        std::fs::read(folder_path.join(&second_claim.location)).unwrap(),
        b"second original"
    );
    assert!(!folder_path.join("a.txt").exists());
    assert!(!folder_path.join("b.txt").exists());
    assert_eq!(saved.load_manifest(&set.id).unwrap(), baseline);

    }).await;
}

#[tokio::test]
async fn interrupted_detach_does_not_publish_stale_deletions_after_reattachment() {
    with_provider(|fixture| async move {
        let (mut engine, set, baseline) = fixture.seed(&[("a.txt", b"remote original")]).await;
        let authored_before = fixture.remote.authored_len(&set.id);
        let manifest_path = fixture
            .config
            .path()
            .join("state")
            .join(format!("{}.json", set.id));
        let manifest_bytes = std::fs::read(&manifest_path).unwrap();
        // Model process loss after remove_set's durable configuration update,
        // before either state-file cleanup call; no process kill is simulated.
        {
            let _lock = storage::lock(&engine.config_root).unwrap();
            engine.config.sets.retain(|item| item.id != set.id);
            engine.persist_config().unwrap();
        }
        drop(engine);
        let replacement = tempfile::tempdir().unwrap();
        let replacement_path = replacement.path().canonicalize().unwrap();
        let mut reopened = fixture.open();
        assert!(reopened.sets().is_empty());
        assert_eq!(reopened.load_manifest(&set.id).unwrap(), baseline);
        let owner = reopened
            .add_set("other owner", replacement_path.clone(), Vec::new())
            .unwrap();
        assert!(
            reopened
                .attach_set(
                    set.id.clone(),
                    "blocked",
                    replacement_path.clone(),
                    Vec::new()
                )
                .is_err()
        );
        assert_eq!(std::fs::read(&manifest_path).unwrap(), manifest_bytes);
        reopened.remove_set(&owner.id).unwrap();
        reopened
            .attach_set(
                set.id.clone(),
                "reattached",
                replacement_path.clone(),
                Vec::new(),
            )
            .unwrap();
        assert_eq!(
            reopened.load_manifest(&set.id).unwrap(),
            Manifest::default()
        );
        let expected = reopened.sets()[0].clone();
        reopened
            .confirm_account(&expected, &"a".repeat(64))
            .await
            .unwrap();
        let report = reopened.sync(&set.id).await.unwrap();
        assert_eq!(report.downloaded, 1);
        assert_eq!(report.deleted_remote, 0);
        assert_eq!(report.deleted_local, 0);
        assert_eq!(
            std::fs::read(replacement_path.join("a.txt")).unwrap(),
            b"remote original"
        );
        assert_eq!(
            std::fs::read(fixture.folder.path().join("a.txt")).unwrap(),
            b"remote original"
        );
        assert_eq!(reopened.load_manifest(&set.id).unwrap(), baseline);
        assert_eq!(fixture.remote.reduced(&set.id), baseline);
        assert!(!fixture.remote.reduced(&set.id).entries["a.txt"].deleted);
        assert_eq!(fixture.remote.authored_len(&set.id), authored_before);
        assert_eq!(reopened.sync(&set.id).await.unwrap(), SyncReport::default());
    })
    .await;
}

#[tokio::test]
async fn backup_batches_submit_linear_metadata_and_keep_all_originals() {
    let measured = Arc::new(Mutex::new(Vec::new()));
    for count in [16_usize, 64] {
        let measured = measured.clone();
        let stage = Arc::new(Mutex::new("preparing inputs"));
        let scenario_stage = stage.clone();
        // This case measures metadata bytes, not elapsed time. Keep its larger
        // durable-I/O workload bounded without changing other scenarios' budgets.
        with_provider_timeout(
            Duration::from_secs(90),
            Some(ScenarioProgress {
                files: count,
                stage,
            }),
            move |fixture| async move {
                let names = (0..count)
                    .map(|index| format!("file-{index:03}.txt"))
                    .collect::<Vec<_>>();
                let originals = (0..count)
                    .map(|index| vec![index as u8; 64])
                    .collect::<Vec<_>>();
                let replacements = (0..count)
                    .map(|index| vec![128 + index as u8; 64])
                    .collect::<Vec<_>>();
                let files = names
                    .iter()
                    .zip(&originals)
                    .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
                    .collect::<Vec<_>>();
                *scenario_stage.lock().unwrap() = "seeding";
                let (mut engine, set, _) = fixture.seed(&files).await;
                *scenario_stage.lock().unwrap() = "publishing replacements";
                for (name, bytes) in names.iter().zip(&replacements) {
                    fixture
                        .remote
                        .publish(&set.id, name, &live(bytes, 20), Some(bytes));
                }
                // Existing counter measures submitted metadata buffers, not physical I/O.
                // Seeding and validation are outside this real overwrite-sync interval.
                *scenario_stage.lock().unwrap() = "syncing replacements";
                let writes = storage::durability_writes::Recorder::start();
                let report = engine.sync(&set.id).await.unwrap();
                let submitted = writes.bytes();
                drop(writes);
                *scenario_stage.lock().unwrap() = "validating retained contents";
                assert_eq!(report.downloaded, count);
                assert_eq!(report.preserved_local.len(), count);
                let config: Config = serde_json::from_slice(
                    &std::fs::read(fixture.config.path().join("config.json")).unwrap(),
                )
                .unwrap();
                assert_eq!(config.sets[0].preserved_copies, report.preserved_local);
                assert_eq!(
                    engine.load_manifest(&set.id).unwrap(),
                    fixture.remote.reduced(&set.id)
                );
                assert!(
                    !fixture
                        .config
                        .path()
                        .join("state")
                        .join(format!("applied-{}.json", set.id))
                        .exists()
                );
                for (name, bytes) in names.iter().zip(&replacements) {
                    assert_eq!(
                        std::fs::read(fixture.folder.path().join(name)).unwrap(),
                        *bytes
                    );
                }
                let original_slices = originals.iter().map(Vec::as_slice).collect::<Vec<_>>();
                fixture.assert_retained(&engine, &set.id, &original_slices);
                measured.lock().unwrap().push((count, submitted));
                *scenario_stage.lock().unwrap() = "complete";
            },
        )
        .await;
    }
    let measured = measured.lock().unwrap();
    assert_eq!(measured.len(), 2);
    assert!(measured[0].1 > 0);
    assert!(
        measured[1].1 <= measured[0].1 * 5,
        "four times the backup work must not rewrite the growing catalog per file: {measured:?}"
    );
}

#[tokio::test]
async fn cancelled_or_failed_backup_batch_is_visible_without_followup_sync() {
    for cancel in [true, false] {
        with_provider(move |fixture| async move {
            let (mut engine, set, _) = fixture
                .seed(&[("a.txt", b"original a"), ("z.txt", b"original z")])
                .await;
            let a = live(b"replacement a", 20);
            let z = live(b"replacement z", 20);
            fixture
                .remote
                .publish(&set.id, "a.txt", &a, Some(b"replacement a"));
            fixture
                .remote
                .publish(&set.id, "z.txt", &z, Some(b"replacement z"));
            let paused = PausedRead {
                path: chunk_path("z.txt", &z, 0),
                arrived: Arc::new(Notify::new()),
                release: Arc::new(Notify::new()),
            };
            let _release_on_drop = ReleaseReadOnDrop(paused.release.clone());
            fixture.remote.0.lock().unwrap().paused_read = Some(paused.clone());
            let config_path = fixture.config.path().join("config.json");
            let config_before = std::fs::read(&config_path).unwrap();
            // The scenario owns this future directly, so every panic/timeout also
            // drops the in-flight sync; no detached child task can outlive fixtures.
            let mut pending = Box::pin(engine.sync(&set.id));
            tokio::select! {
                gate = tokio::time::timeout(Duration::from_secs(5), paused.arrived.notified()) => {
                    gate.expect("second download did not reach its gate");
                }
                _ = &mut pending => panic!("sync finished before the selected download gate"),
            }
            assert_eq!(
                std::fs::read(fixture.folder.path().join("a.txt")).unwrap(),
                b"replacement a"
            );
            assert_eq!(
                std::fs::read(fixture.folder.path().join("z.txt")).unwrap(),
                b"original z"
            );
            assert_eq!(
                std::fs::read(&config_path).unwrap(),
                config_before,
                "the first committed backup must not rewrite the complete catalog"
            );
            if cancel {
                drop(pending); // Exercise cancellation by dropping the suspended sync.
                paused.release.notify_one();
                drop(engine);
            } else {
                // Fail final manifest publication after the second backup commits.
                // Directly inspect config before reopening: projection cannot mask
                // a missing pre-Finish durable-listing barrier in this assertion.
                let manifest_path = fixture
                    .config
                    .path()
                    .join("state")
                    .join(format!("{}.json", set.id));
                let manifest_before = std::fs::read(&manifest_path).unwrap();
                std::fs::remove_file(&manifest_path).unwrap();
                std::fs::create_dir(&manifest_path).unwrap();
                paused.release.notify_one();
                let result = tokio::time::timeout(Duration::from_secs(5), &mut pending)
                    .await
                    .expect("failed sync did not stop");
                drop(pending);
                assert!(
                    result.is_err(),
                    "owned manifest obstacle must stop final publication"
                );
                let saved: Config =
                    serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
                assert_eq!(saved.sets[0].preserved_copies.len(), 2);
                fixture.assert_retained(&engine, &set.id, &[b"original a", b"original z"]);
                drop(engine);
                std::fs::remove_dir(&manifest_path).unwrap();
                std::fs::write(&manifest_path, manifest_before).unwrap();
            }
            fixture.remote.0.lock().unwrap().paused_read = None;
            let log_path = fixture
                .config
                .path()
                .join("state")
                .join(format!("applied-{}.json", set.id));
            let config_bytes = std::fs::read(&config_path).unwrap();
            let log_bytes = std::fs::read(&log_path).unwrap();
            let writes = storage::durability_writes::Recorder::start();
            let reopened = fixture.open();
            assert_eq!(writes.bytes(), 0);
            drop(writes);
            assert_eq!(
                reopened.sets()[0].preserved_copies.len(),
                if cancel { 1 } else { 2 }
            );
            let originals: &[&[u8]] = if cancel {
                &[b"original a"]
            } else {
                &[b"original a", b"original z"]
            };
            fixture.assert_retained(&reopened, &set.id, originals);
            assert_eq!(std::fs::read(&config_path).unwrap(), config_bytes);
            assert_eq!(std::fs::read(&log_path).unwrap(), log_bytes);
        })
        .await;
    }
}

#[tokio::test]
async fn startup_lists_committed_copies_without_root_and_before_finish_retirement() {
    with_provider(|fixture| async move {
        fixture.remote.0.lock().unwrap().fail_registration = true;
    for finishing in [false, true] {
        let config = tempfile::tempdir().unwrap();
        let parent = tempfile::tempdir().unwrap();
        let folder = parent.path().join("online");
        std::fs::create_dir(&folder).unwrap();
        let folder = folder.canonicalize().unwrap();
        let config_path = config.path().canonicalize().unwrap();
        let endpoint = fixture.endpoint.clone();
        let mut engine =
            SyncEngine::open_with_endpoint(config_path.clone(), endpoint.clone()).unwrap();
        let set = engine
            .add_set("read-only listing", folder.clone(), Vec::new())
            .unwrap();
    engine.config.sets[0].account_id = Some("a".repeat(64));
    engine.persist_config().unwrap();
        std::fs::write(folder.join("a.txt"), b"original").unwrap();
        let baseline = Manifest {
            entries: BTreeMap::from([("a.txt".into(), live(b"original", 10))]),
        };
        let merged = Manifest {
            entries: BTreeMap::from([("a.txt".into(), deleted(20))]),
        };
        engine.save_manifest(&set.id, &baseline).unwrap();
        let root = storage::directory(&folder, false).unwrap();
        let mut progress =
            applied::Progress::open(&engine.state_dir().unwrap(), &set.id, &root, &baseline)
                .unwrap();
        progress
            .begin(
                &root,
                "a.txt",
                "a.txt",
                baseline.entries.get("a.txt"),
                &deleted(20),
                None,
            )
            .unwrap();
        let claim =
            storage::claim_with(&root, "a.txt", "", false, |claim| progress.backup(claim)).unwrap();
        progress.commit().unwrap();
        let location = claim.location.clone();
        drop(claim);
        if finishing {
            // Model an older interruption cut: matching Finish and manifest,
            // but no independent catalog publication yet.
            progress.finish(&merged).unwrap();
            engine.save_manifest(&set.id, &merged).unwrap();
        }
        drop(progress);
        drop(root);
        drop(engine);
        let log_path = config_path
            .join("state")
            .join(format!("applied-{}.json", set.id));
        let config_bytes = std::fs::read(config_path.join("config.json")).unwrap();
        let log_bytes = std::fs::read(&log_path).unwrap();
        let offline = parent.path().join("offline");
        std::fs::rename(&folder, &offline).unwrap();
        let writes = storage::durability_writes::Recorder::start();
        let mut reopened =
            SyncEngine::open_with_endpoint(config_path.clone(), endpoint.clone()).unwrap();
        assert_eq!(reopened.sets()[0].preserved_copies, vec![location.clone()]);
        assert_eq!(writes.bytes(), 0);
        drop(writes);
        assert_eq!(
            std::fs::read(config_path.join("config.json")).unwrap(),
            config_bytes
        );
        assert_eq!(std::fs::read(&log_path).unwrap(), log_bytes);
        assert!(
            !folder.exists(),
            "startup listing must not recreate the unavailable root"
        );
        std::fs::rename(&offline, &folder).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(5), reopened.sync(&set.id))
            .await
            .expect("registration failure did not return");
        assert!(matches!(outcome, Err(Error::Centeral(ref message)) if message.contains("registration unavailable after authentication")));
        drop(reopened);
        let saved = SyncEngine::open_with_endpoint(config_path, endpoint).unwrap();
        assert_eq!(saved.sets()[0].preserved_copies, vec![location.clone()]);
        assert_eq!(std::fs::read(folder.join(location)).unwrap(), b"original");
        assert_eq!(
            saved.load_manifest(&set.id).unwrap(),
            if finishing { merged } else { baseline }
        );
        assert_eq!(log_path.exists(), !finishing);
    }

    }).await;
}

#[test]
fn startup_keeps_unreadable_backup_listing_and_names_its_set() {
    let config = tempfile::tempdir().unwrap();
    let folder = tempfile::tempdir().unwrap();
    let config_path = config.path().canonicalize().unwrap();
    let endpoint = config_path.join("missing-endpoint.json");
    let mut engine = SyncEngine::open_with_endpoint(config_path.clone(), endpoint.clone()).unwrap();
    let set = engine
        .add_set(
            "corrupt listing",
            folder.path().canonicalize().unwrap(),
            Vec::new(),
        )
        .unwrap();
    let log_path = config_path
        .join("state")
        .join(format!("applied-{}.json", set.id));
    let damaged = b"invalid retained-copy journal\n";
    std::fs::write(&log_path, damaged).unwrap();
    let config_before = std::fs::read(config_path.join("config.json")).unwrap();
    drop(engine);
    let writes = storage::durability_writes::Recorder::start();
    let error = match SyncEngine::open_with_endpoint(config_path.clone(), endpoint) {
        Err(error) => error.to_string(),
        Ok(_) => panic!("damaged committed-listing metadata must not be silently discarded"),
    };
    assert!(error.contains(&set.id), "{error}");
    assert!(error.contains("recovery data has been kept"), "{error}");
    assert_eq!(writes.bytes(), 0);
    drop(writes);
    assert_eq!(std::fs::read(&log_path).unwrap(), damaged);
    assert_eq!(
        std::fs::read(config_path.join("config.json")).unwrap(),
        config_before
    );
}

#[tokio::test]
async fn startup_during_recase_keeps_only_materialized_backup_paths() {
    with_provider(|fixture| async move {
        fixture.remote.0.lock().unwrap().fail_registration = true;
    let config = tempfile::tempdir().unwrap();
    let folder = tempfile::tempdir().unwrap();
    let config_path = config.path().canonicalize().unwrap();
    let folder_path = folder.path().canonicalize().unwrap();
    let endpoint = fixture.endpoint.clone();
    let mut engine = SyncEngine::open_with_endpoint(config_path.clone(), endpoint.clone()).unwrap();
    let set = engine
        .add_set("recase listing", folder_path.clone(), Vec::new())
        .unwrap();
    engine.config.sets[0].account_id = Some("a".repeat(64));
    engine.persist_config().unwrap();
    std::fs::create_dir(folder_path.join("Docs")).unwrap();
    std::fs::write(folder_path.join("Docs/a.txt"), b"original").unwrap();
    let baseline = Manifest {
        entries: BTreeMap::from([("Docs/a.txt".into(), live(b"original", 10))]),
    };
    engine.save_manifest(&set.id, &baseline).unwrap();
    let root = storage::directory(&folder_path, false).unwrap();
    let state = engine.state_dir().unwrap();
    let mut progress = applied::Progress::open(&state, &set.id, &root, &baseline).unwrap();
    progress
        .begin(
            &root,
            "Docs/a.txt",
            "Docs/a.txt",
            baseline.entries.get("Docs/a.txt"),
            &deleted(20),
            None,
        )
        .unwrap();
    let (backup_parent, backup_name) = storage::parent(&root, "Docs/a.txt", false).unwrap();
    let claim = storage::claim_with(&backup_parent, &backup_name, "Docs", false, |claim| {
        progress.backup(claim)
    })
    .unwrap();
    progress.commit().unwrap();
    let old_location = claim.location.clone();
    drop(claim);
    drop(backup_parent); // Release the child handle before the Windows directory move.
    engine.config.sets[0]
        .preserved_copies
        .push(old_location.clone());
    engine.persist_config().unwrap();
    let recase_name = format!("recase-{}.json", set.id);
    let journal =
        recase::Journal::begin(&root, &state, &recase_name, "Docs".into(), "docs".into()).unwrap();
    journal.complete(&root).unwrap();
    journal.rewrite_preserved(&mut engine.config.sets[0].preserved_copies);
    engine.persist_config().unwrap();
    let new_location = engine.config.sets[0].preserved_copies[0].clone();
    assert_ne!(old_location, new_location);
    // Stop between durable config rewrite and applied-log Rebase/recase clear.
    drop(progress);
    drop(state);
    drop(root);
    drop(engine);
    let log_path = config_path
        .join("state")
        .join(format!("applied-{}.json", set.id));
    let recase_path = config_path.join("state").join(recase_name);
    let config_bytes = std::fs::read(config_path.join("config.json")).unwrap();
    let log_bytes = std::fs::read(&log_path).unwrap();
    let recase_bytes = std::fs::read(&recase_path).unwrap();
    let writes = storage::durability_writes::Recorder::start();
    let mut reopened =
        SyncEngine::open_with_endpoint(config_path.clone(), endpoint.clone()).unwrap();
    assert_eq!(
        reopened.sets()[0].preserved_copies,
        vec![new_location.clone()]
    );
    assert_eq!(writes.bytes(), 0);
    drop(writes);
    assert_eq!(
        std::fs::read(config_path.join("config.json")).unwrap(),
        config_bytes
    );
    assert_eq!(std::fs::read(&log_path).unwrap(), log_bytes);
    assert_eq!(std::fs::read(&recase_path).unwrap(), recase_bytes);
    assert_eq!(
        std::fs::read(folder_path.join(&new_location)).unwrap(),
        b"original"
    );
    let outcome = tokio::time::timeout(Duration::from_secs(5), reopened.sync(&set.id))
        .await
        .expect("registration failure did not return");
    assert!(matches!(outcome, Err(Error::Centeral(ref message)) if message.contains("registration unavailable after authentication")));
    drop(reopened);
    let saved = SyncEngine::open_with_endpoint(config_path, endpoint).unwrap();
    assert_eq!(saved.sets()[0].preserved_copies, vec![new_location]);
    assert!(!recase_path.exists());

    }).await;
}

// Both endpoints share one scenario deadline and one cleanup owner. A timeout
// cannot drop an inner helper while its server and scenario continue detached.
async fn with_two_providers<F, Fut>(scenario: F)
where
    F: FnOnce(Fixture, Fixture) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let directories = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let endpoints = directories
        .iter()
        .map(|dir| dir.path().canonicalize().unwrap().join("endpoint.json"))
        .collect::<Vec<_>>();
    let remotes = [FakeProvider::default(), FakeProvider::default()];
    // Bind both before spawning either server, so setup failure owns no tasks.
    let mut servers = Vec::new();
    for (endpoint, remote) in endpoints.iter().zip(&remotes) {
        servers.push(
            tokio::time::timeout(
                Duration::from_secs(5),
                Server::bind(endpoint, remote.clone()),
            )
            .await
            .expect("local server bind timed out")
            .unwrap(),
        );
    }
    let mut fixtures = endpoints
        .into_iter()
        .zip(remotes)
        .map(|(endpoint, remote)| Fixture {
            config: tempfile::tempdir().unwrap(),
            folder: tempfile::tempdir().unwrap(),
            endpoint,
            remote,
        });
    let first = fixtures.next().unwrap();
    let second = fixtures.next().unwrap();
    let mut server_tasks = tokio::task::JoinSet::new();
    let mut stops = Vec::new();
    for server in servers {
        let (stop, stopped) = oneshot::channel::<()>();
        stops.push(stop);
        server_tasks.spawn(server.run_until(async move {
            let _ = stopped.await;
        }));
    }
    let mut scenario_tasks = tokio::task::JoinSet::new();
    scenario_tasks.spawn(scenario(first, second));
    let outcome = tokio::time::timeout(Duration::from_secs(30), scenario_tasks.join_next()).await;
    let scenario_cleanup = if outcome.is_err() {
        scenario_tasks.abort_all();
        Some(
            tokio::time::timeout(Duration::from_secs(5), async {
                while scenario_tasks.join_next().await.is_some() {}
            })
            .await,
        )
    } else {
        None
    };
    for stop in stops {
        let _ = stop.send(());
    }
    let shutdown = tokio::time::timeout(Duration::from_secs(5), async {
        let mut outcomes = Vec::new();
        while let Some(result) = server_tasks.join_next().await {
            outcomes.push(result);
        }
        outcomes
    })
    .await;
    let forced_shutdown = if shutdown.is_err() {
        server_tasks.abort_all();
        Some(
            tokio::time::timeout(Duration::from_secs(5), async {
                while server_tasks.join_next().await.is_some() {}
            })
            .await,
        )
    } else {
        None
    };
    // Report only after every normal/failure path has attempted observed joins.
    assert!(
        scenario_cleanup.is_none_or(|result| result.is_ok()),
        "cancelled scenario did not stop"
    );
    assert!(
        forced_shutdown.is_none_or(|result| result.is_ok()),
        "cancelled local servers did not stop"
    );
    let stopped = shutdown.expect("local server shutdown timed out");
    assert_eq!(stopped.len(), 2);
    for result in stopped {
        result.unwrap().unwrap();
    }
    outcome
        .expect("sync scenario timed out")
        .expect("missing scenario result")
        .unwrap();
}

#[tokio::test]
async fn legacy_account_confirmation_is_explicit_exact_and_locally_removable() {
    with_two_providers(|fixture, source| async move {
        // A real, independently created bundle can be restored after the absent-bundle check.
        let (_, existing, _) = source.seed(&[("remote.txt", b"existing bytes")]).await;
        let image = source.remote.image();
        fixture.write_at("keep.txt", b"local bytes", 10);
        let mut engine = fixture.open();
        let set = engine
            .attach_set(
                existing.id.clone(),
                "legacy",
                fixture.folder.path().canonicalize().unwrap(),
                vec![],
            )
            .unwrap();
        assert!(!set.resource_creation_pending);
        assert!(engine.pending_creations().unwrap().is_empty());
        let config_path = fixture.config.path().join("config.json");
        let mut old: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
        let row = old["sets"][0].as_object_mut().unwrap();
        row.remove("account_id");
        row.remove("resource_creation_pending");
        std::fs::write(&config_path, serde_json::to_vec(&old).unwrap()).unwrap();
        drop(engine);
        let before = std::fs::read(&config_path).unwrap();
        let mut engine = fixture.open();
        assert!(engine.sets()[0].account_id.is_none());
        assert!(matches!(
            engine.sync(&set.id).await,
            Err(Error::UnconfirmedAccount)
        ));
        assert_eq!(std::fs::read(&config_path).unwrap(), before);
        assert_eq!(fixture.remote.0.lock().unwrap().requests, 0);
        let shown = engine.sets()[0].clone();
        assert!(matches!(
            engine.confirm_account(&shown, &"b".repeat(64)).await,
            Err(Error::AccountMismatch { .. })
        ));
        assert_eq!(std::fs::read(&config_path).unwrap(), before);
        engine.set_enabled(&set.id, false).unwrap();
        let changed = std::fs::read(&config_path).unwrap();
        let stale = engine.confirm_account(&shown, &"a".repeat(64)).await.unwrap_err();
        assert!(matches!(stale, Error::Centeral(ref s) if s.contains("pending folder setup changed")), "{stale}");
        assert_eq!(std::fs::read(&config_path).unwrap(), changed);
        let reviewed = engine.sets()[0].clone();
        let error = engine
            .confirm_account(&reviewed, &"a".repeat(64))
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::Centeral(ref s) if s.contains("Retry alone cannot create missing legacy resources")),
            "{error}"
        );
        assert_eq!(std::fs::read(&config_path).unwrap(), changed);
        assert_eq!(fixture.remote.image(), ProviderImage::default());
        assert!(fixture.remote.0.lock().unwrap().mutations.is_empty());
        fixture.remote.restore(&image);
        let owned = engine
            .confirm_account(&reviewed, &"a".repeat(64))
            .await
            .unwrap();
        assert_eq!(owned.account_id.as_deref(), Some("a".repeat(64).as_str()));
        assert!(
            owned.last_sync_ms.is_none(),
            "confirmation must not synchronize"
        );
        let confirmed = std::fs::read(&config_path).unwrap();
        // Publication registers the app, not the three existing resources or any user data.
        assert_eq!(fixture.remote.0.lock().unwrap().mutations, [Mutation::App]);
        assert_eq!(fixture.remote.image(), image);
        assert!(
            engine
                .confirm_account(&owned, &"b".repeat(64))
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&config_path).unwrap(), confirmed);
        assert_eq!(fixture.remote.0.lock().unwrap().mutations, [Mutation::App]);
        engine.endpoint_path = Some(fixture.config.path().join("offline-endpoint"));
        engine.remove_set(&set.id).unwrap();
        assert!(fixture.open().sets().is_empty());
        assert_eq!(fixture.remote.image(), image);
        assert_eq!(
            std::fs::read(fixture.folder.path().join("keep.txt")).unwrap(),
            b"local bytes"
        );
    })
    .await;
}

#[tokio::test]
async fn account_turnover_rejects_saved_sync_and_captured_attach_without_mutations() {
    with_two_providers(|first, replacement| async move {
        replacement.remote.0.lock().unwrap().account_id = Some("b".repeat(64));
        let (mut engine, set, baseline) = first.seed(&[("keep.txt", b"account a bytes")]).await;
        let chooser_config = tempfile::tempdir().unwrap();
        let chooser = SyncEngine::open_with_endpoint(
            chooser_config.path().to_owned(),
            first.endpoint.clone(),
        )
        .unwrap();
        let discovery = chooser.discover().await.unwrap();
        assert_eq!(discovery.account_id, "a".repeat(64));
        let selected = discovery
            .available
            .into_iter()
            .find(|item| item.id == set.id)
            .unwrap();
        assert_eq!(selected.account_id, discovery.account_id);
        assert_eq!(selected.can_write, Some(true));
        std::fs::create_dir(first.folder.path().join("Folder")).unwrap();
        std::fs::write(
            first.folder.path().join("Folder/retained.txt"),
            b"pending recovery bytes",
        )
        .unwrap();
        let root = storage::directory(first.folder.path(), false).unwrap();
        let state = engine.state_dir().unwrap();
        let recase_name = format!("recase-{}.json", set.id);
        recase::Journal::begin(
            &root,
            &state,
            &recase_name,
            "Folder".into(),
            "folder".into(),
        )
        .unwrap();
        let recase_before = storage::read_optional(&state, &recase_name).unwrap();
        let config_path = first.config.path().join("config.json");
        let manifest_path = first
            .config
            .path()
            .join("state")
            .join(format!("{}.json", set.id));
        let config_before = std::fs::read(&config_path).unwrap();
        let manifest_before = std::fs::read(&manifest_path).unwrap();
        std::fs::write(
            &first.endpoint,
            std::fs::read(&replacement.endpoint).unwrap(),
        )
        .unwrap();
        let new_root = replacement.folder.path().join("never-created");
        assert!(matches!(
            engine
                .add_set_for_account(&selected.account_id, "new", new_root.clone(), vec![])
                .await,
            Err(Error::AccountMismatch { .. })
        ));
        assert!(matches!(
            engine
                .attach_set_for_account(&selected, "selected", new_root.clone(), vec![])
                .await,
            Err(Error::AccountMismatch { .. })
        ));
        assert!(matches!(
            engine.sync(&set.id).await,
            Err(Error::AccountMismatch { .. })
        ));
        // Even a current-account choice with the same ID cannot adopt the old row.
        let other_account = AvailableSet {
            can_write: None,
            account_id: "b".repeat(64),
            ..selected.clone()
        };
        assert!(
            engine
                .attach_set_for_account(&other_account, "same ID", new_root.clone(), vec![])
                .await
                .is_err()
        );
        assert!(!new_root.exists());
        assert_eq!(std::fs::read(&config_path).unwrap(), config_before);
        assert_eq!(std::fs::read(&manifest_path).unwrap(), manifest_before);
        assert_eq!(engine.load_manifest(&set.id).unwrap(), baseline);
        assert_eq!(
            storage::read_optional(&state, &recase_name).unwrap(),
            recase_before
        );
        assert!(first.folder.path().join("Folder").is_dir());
        // Inspect stored spellings: lowercase lookup aliases Folder on an
        // insensitive volume and cannot establish that no recase occurred.
        let spellings = std::fs::read_dir(first.folder.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<BTreeSet<_>>();
        assert!(spellings.contains(std::ffi::OsStr::new("Folder")));
        assert!(!spellings.contains(std::ffi::OsStr::new("folder")));
        assert_eq!(
            std::fs::read(first.folder.path().join("Folder/retained.txt")).unwrap(),
            b"pending recovery bytes"
        );
        assert_eq!(
            std::fs::read(first.folder.path().join("keep.txt")).unwrap(),
            b"account a bytes"
        );
        let other = replacement.remote.0.lock().unwrap();
        assert!(other.mutations.is_empty());
        assert!(other.resources.is_empty() && other.objects.is_empty() && other.records.is_empty());
    })
    .await;
}

#[tokio::test]
async fn one_sync_stays_pinned_and_a_same_account_restart_gets_a_fresh_pin() {
    // A new endpoint, the same account, and the same resource identities are distinct facts.
    for (same_account, same_bundle) in [(false, true), (true, false), (true, true)] {
        with_two_providers(move |first, replacement| async move {
            replacement.remote.0.lock().unwrap().account_id =
                Some(if same_account { "a" } else { "b" }.repeat(64));
            let (mut engine, set, _) = first.seed(&[("keep.txt", b"initial")]).await;
            first.write_at("keep.txt", b"changed while endpoint is replaced", 40);
            let replacement_endpoint = std::fs::read(&replacement.endpoint).unwrap();
            first.remote.0.lock().unwrap().swap_endpoint_on_identity =
                Some((first.endpoint.clone(), replacement_endpoint.clone()));
            assert_eq!(engine.sync(&set.id).await.unwrap().uploaded, 1);
            assert_eq!(
                std::fs::read(&first.endpoint).unwrap(),
                replacement_endpoint
            );
            let expected = first.remote.reduced(&set.id).entries["keep.txt"].clone();
            assert_eq!(
                expected.content_hash,
                digest(b"changed while endpoint is replaced")
            );
            assert!(
                replacement.remote.0.lock().unwrap().mutations.is_empty(),
                "the in-flight run must not send writes to the replacement"
            );
            let first_image = first.remote.image();
            let first_requests = first.remote.0.lock().unwrap().requests;
            if same_bundle {
                replacement.remote.restore(&first_image);
            }
            let replacement_before = replacement.remote.image();
            let next_bytes = b"a different edit after the endpoint changed";
            first.write_at("keep.txt", next_bytes, 80);
            let config = first.config.path().join("config.json");
            let state = engine.state_dir().unwrap();
            let pins = format!("{}.bundle.json", set.id);
            let pins_before = storage::read_optional(&state, &pins).unwrap().unwrap();
            let config_before = std::fs::read(&config).unwrap();
            let manifest = format!("{}.json", set.id);
            let manifest_before = storage::read_optional(&state, &manifest).unwrap().unwrap();
            let applied = format!("applied-{}.json", set.id);
            let applied_before = storage::read_optional(&state, &applied).unwrap();

            let result = engine.sync(&set.id).await;
            if same_account && same_bundle {
                assert_eq!(result.unwrap().uploaded, 1);
                let after = replacement.remote.reduced(&set.id);
                let newest = &after.entries["keep.txt"];
                assert_eq!(newest.content_hash, digest(next_bytes));
                assert_ne!(newest, &expected);
                let s = replacement.remote.0.lock().unwrap();
                assert_eq!(s.mutations, [Mutation::App, Mutation::Put, Mutation::Append]);
                assert_eq!(s.resources, first_image.resources);
                let object = (files_resource(&set.id), chunk_path("keep.txt", newest, 0));
                assert_eq!(s.objects[&object].as_slice(), next_bytes);
            } else {
                let error = result.unwrap_err();
                if same_account {
                    assert!(matches!(error, Error::Centeral(ref s) if s.contains("a previously bound resource is missing")), "{error}");
                    // App registration precedes bundle validation; no resource registration or data write.
                    assert_eq!(replacement.remote.0.lock().unwrap().mutations, [Mutation::App]);
                } else {
                    assert!(matches!(error, Error::AccountMismatch { .. }), "{error}");
                    assert!(replacement.remote.0.lock().unwrap().mutations.is_empty());
                }
                assert_eq!(replacement.remote.image(), replacement_before);
                assert_eq!(std::fs::read(&config).unwrap(), config_before);
                assert_eq!(storage::read_optional(&state, &manifest).unwrap().unwrap(), manifest_before);
                assert_eq!(storage::read_optional(&state, &applied).unwrap(), applied_before);
            }
            assert_eq!(storage::read_optional(&state, &pins).unwrap().unwrap(), pins_before);
            assert_eq!(std::fs::read(first.folder.path().join("keep.txt")).unwrap(), next_bytes);
            assert_eq!(first.remote.image(), first_image);
            assert_eq!(first.remote.0.lock().unwrap().requests, first_requests);
            assert_eq!(
                engine.sets()[0].account_id.as_deref(),
                Some("a".repeat(64).as_str())
            );
        })
        .await;
    }
}
