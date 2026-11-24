//! Real SyncEngine/filesystem/SDK framing against an owned deterministic handler.
//! This does not establish cross-device transport or real Provider ACL enforcement.
use super::*;
use centeral_sdk::protocol::{
    AppRecord, ConnectionPolicy, GroupRole, Request, ResourceAccessGrant, ResourceAccessRecord,
    ResourceKey, ResourceRecord, Response, ValueRange,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const ACCOUNT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SET: &str = "11111111111111111111111111111111";
const FILE: &str = "remote.bin";

struct Remote {
    snapshot: Vec<u8>,
    log: Vec<Vec<u8>>,
    objects: BTreeMap<String, Vec<u8>>,
    file_reads: usize,
    snapshot_reads: usize,
    log_reads: usize,
    access_reads: usize,
    unexpected: Vec<String>,
}

fn data(seed: u8) -> Vec<u8> {
    (0..CHUNK_SIZE * 2 + 17)
        .map(|index| (index as u8).wrapping_add(seed))
        .collect()
}

fn entry(bytes: &[u8], revision: u64) -> ManifestEntry {
    let hash = digest(bytes);
    ManifestEntry {
        content_hash: hash.clone(),
        size: bytes.len() as u64,
        modified_ms: revision,
        deleted: false,
        origin: "bb".repeat(16),
        chunks: chunk_count(bytes.len() as u64, CHUNK_SIZE as u64).unwrap(),
        object_key: Some(format!("{hash}-{CHUNK_SIZE}")),
    }
}

impl Remote {
    fn initial() -> Self {
        let bytes = data(3);
        let first = entry(&bytes, 100);
        let snapshot = serde_json::to_vec(&Manifest {
            entries: BTreeMap::from([(FILE.into(), first.clone())]),
        })
        .unwrap();
        let mut remote = Self {
            snapshot,
            log: Vec::new(),
            objects: BTreeMap::new(),
            file_reads: 0,
            snapshot_reads: 0,
            log_reads: 0,
            access_reads: 0,
            unexpected: Vec::new(),
        };
        remote.add_objects(&first, &bytes);
        remote
    }

    fn add_objects(&mut self, revision: &ManifestEntry, bytes: &[u8]) {
        for (index, chunk) in bytes.chunks(CHUNK_SIZE).enumerate() {
            self.objects
                .insert(chunk_path(FILE, revision, index as u32), chunk.to_vec());
        }
    }

    fn append(&mut self, entry: ManifestEntry) {
        self.log.push(
            serde_json::to_vec(&EntryRecord {
                path: FILE.into(),
                entry,
            })
            .unwrap(),
        );
    }
}

fn resources() -> Vec<ResourceRecord> {
    [
        (files_resource(SET), ResourceKind::Hyperdrive),
        (manifest_resource(SET), ResourceKind::KeyValue),
        (entries_resource(SET), ResourceKind::AppendOnlyLog),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (id, kind))| ResourceRecord {
        key: ResourceKey {
            app_id: APP_ID.into(),
            resource_id: id,
        },
        display_name: "Owned read-only fixture".into(),
        kind,
        public_key: format!("{:064x}", index + 1),
        metadata: BTreeMap::from([
            ("centeralsync.set_id".into(), SET.into()),
            ("centeralsync.name".into(), "Remote fixture".into()),
            ("centeralsync.alpha".into(), "true".into()),
        ]),
    })
    .collect()
}

struct ReadOnlyHandler(Arc<Mutex<Remote>>);

impl ReadOnlyHandler {
    fn unexpected(&self, request: &Request) -> Response {
        let operation = serde_json::to_value(request).unwrap()["operation"]
            .as_str()
            .unwrap_or("unknown")
            .to_owned();
        self.0.lock().unwrap().unexpected.push(operation.clone());
        Response::Error {
            code: "fixture_unexpected".into(),
            message: format!("read-only fixture rejected {operation}"),
        }
    }
}

impl centeral_sdk::Handler for ReadOnlyHandler {
    async fn handle(&self, app_id: &str, request: Request) -> Response {
        if app_id != APP_ID {
            return self.unexpected(&request);
        }
        match request {
            Request::Ping => Response::Pong,
            Request::GetIdentity => Response::Identity {
                public_key: ACCOUNT.into(),
                connection_policy: ConnectionPolicy::Open,
            },
            Request::RegisterApp(registration) => Response::App(AppRecord {
                id: APP_ID.into(),
                display_name: registration.display_name,
                protocols: registration.protocols,
            }),
            Request::ListResources => Response::Resources(resources()),
            Request::GetResourceAccess {
                resource_id,
                expected_public_key,
            } => {
                let Some(record) = resources().into_iter().find(|record| {
                    record.key.resource_id == resource_id
                        && record.public_key == expected_public_key
                }) else {
                    return Response::Error {
                        code: "fixture_identity".into(),
                        message: "wrong resource identity".into(),
                    };
                };
                self.0.lock().unwrap().access_reads += 1;
                Response::ResourceAccess(ResourceAccessRecord {
                    key: record.key,
                    public_key: record.public_key,
                    can_read: true,
                    can_write: false,
                    grants: vec![ResourceAccessGrant::Group {
                        group_id: "owned-fixture-group".into(),
                        role: GroupRole::Spectator,
                    }],
                })
            }
            Request::KvGetSnapshotRange {
                resource_id,
                key,
                offset,
                length,
                expected_hash,
            } if resource_id == manifest_resource(SET) && key == MANIFEST_KEY => {
                let mut remote = self.0.lock().unwrap();
                remote.snapshot_reads += 1;
                let hash = digest(&remote.snapshot);
                if offset > remote.snapshot.len() as u64
                    || length == 0
                    || length > CHUNK_SIZE as u32
                    || expected_hash
                        .as_ref()
                        .is_some_and(|expected| expected != &hash)
                {
                    return Response::Error {
                        code: "fixture_snapshot".into(),
                        message: "invalid snapshot request".into(),
                    };
                }
                let start = offset as usize;
                let end = (start + length as usize).min(remote.snapshot.len());
                Response::ValueRange(ValueRange {
                    value: Some(remote.snapshot[start..end].to_vec()),
                    content_hash: Some(hash),
                    total_size: remote.snapshot.len() as u64,
                })
            }
            Request::LogRead {
                resource_id,
                start,
                limit,
            } if resource_id == entries_resource(SET) => {
                let mut remote = self.0.lock().unwrap();
                remote.log_reads += 1;
                if start > remote.log.len() as u64 || limit == 0 || limit > REMOTE_LOG_READ_BATCH {
                    return Response::Error {
                        code: "fixture_log".into(),
                        message: "invalid log request".into(),
                    };
                }
                Response::Blocks(
                    remote
                        .log
                        .iter()
                        .skip(start as usize)
                        .take(limit as usize)
                        .cloned()
                        .collect(),
                )
            }
            Request::FileGet { resource_id, path } if resource_id == files_resource(SET) => {
                let mut remote = self.0.lock().unwrap();
                remote.file_reads += 1;
                Response::Value(remote.objects.get(&path).cloned())
            }
            // In particular: no RegisterResource, FilePut/Delete, KvPut/Delete,
            // LogAppend, sharing, group mutation or unexpected fallback API.
            unexpected => self.unexpected(&unexpected),
        }
    }
}

#[derive(Clone)]
struct Fixture {
    root: PathBuf,
    endpoint: PathBuf,
    remote: Arc<Mutex<Remote>>,
}

impl Fixture {
    async fn attach(&self) -> (SyncEngine, SyncSet, PathBuf) {
        let config = self.root.join("config");
        let folder = self.root.join("folder");
        let mut engine =
            SyncEngine::open_with_endpoint(config.clone(), self.endpoint.clone()).unwrap();
        let available = AvailableSet {
            can_write: None,
            id: SET.into(),
            name: "Remote fixture".into(),
            account_id: ACCOUNT.into(),
        };
        let set = engine
            .attach_set_for_account_with_mode(
                &available,
                "Receive fixture",
                folder,
                Vec::new(),
                SyncMode::ReceiveOnly,
            )
            .await
            .unwrap();
        assert_eq!(set.mode, SyncMode::ReceiveOnly);
        assert!(!set.resource_creation_pending);
        assert_eq!(engine.config.sets_version, 2);
        (engine, set, config)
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
    let remote = Arc::new(Mutex::new(Remote::initial()));
    let server = centeral_sdk::Server::bind(&endpoint, ReadOnlyHandler(remote.clone()))
        .await
        .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let mut server_task = tokio::spawn(server.run_until(async move {
        let _ = stopped.await;
    }));
    let mut task = tokio::spawn(exercise(Fixture {
        root,
        endpoint: endpoint.clone(),
        remote: remote.clone(),
    }));
    let outcome = tokio::time::timeout(Duration::from_secs(40), &mut task).await;
    if outcome.is_err() {
        task.abort();
        let _ = task.await;
    }
    let _ = stop.send(());
    let shutdown = tokio::time::timeout(Duration::from_secs(5), &mut server_task).await;
    if shutdown.is_err() {
        server_task.abort();
        let _ = server_task.await;
    }
    // Join the owned server before propagating test assertions or timeout failure.
    outcome
        .expect("receive-only exercise timed out")
        .expect("receive-only exercise panicked");
    shutdown
        .expect("owned SDK server did not close normally")
        .expect("owned SDK server panicked")
        .expect("owned SDK server failed");
    assert!(
        !endpoint.exists(),
        "owned endpoint survived ordinary shutdown"
    );
    let remote = remote.lock().unwrap();
    assert!(
        remote.unexpected.is_empty(),
        "unexpected requests: {:?}",
        remote.unexpected
    );
    assert!(remote.access_reads >= 3 && remote.snapshot_reads > 0 && remote.log_reads > 0);
}

#[tokio::test]
async fn receive_only_real_engine_downloads_then_applies_remote_deletion_and_reopens() {
    with_fixture(|fixture| async move {
        let (mut engine, set, config) = fixture.attach().await;
        let first = engine.sync(&set.id).await.unwrap();
        assert_eq!(first.downloaded, 1);
        assert_eq!(
            (first.uploaded, first.deleted_remote, first.conflicts),
            (0, 0, 0)
        );
        assert_eq!(std::fs::read(set.local_root.join(FILE)).unwrap(), data(3));
        assert_eq!(fixture.remote.lock().unwrap().file_reads, 3);
        let accepted = engine.load_manifest(&set.id).unwrap();
        assert_eq!(accepted.entries[FILE], entry(&data(3), 100));
        let deletion = ManifestEntry {
            content_hash: String::new(),
            size: 0,
            modified_ms: 200,
            deleted: true,
            origin: "bb".repeat(16),
            chunks: 0,
            object_key: None,
        };
        fixture.remote.lock().unwrap().append(deletion.clone());
        let second = engine.sync(&set.id).await.unwrap();
        assert_eq!(second.deleted_local, 1);
        assert_eq!(
            (
                second.uploaded,
                second.downloaded,
                second.deleted_remote,
                second.conflicts
            ),
            (0, 0, 0, 0)
        );
        assert!(!set.local_root.join(FILE).exists());
        assert_eq!(fixture.remote.lock().unwrap().file_reads, 3);
        assert_eq!(
            engine.load_manifest(&set.id).unwrap().entries[FILE],
            deletion
        );
        drop(engine);
        let mut reopened =
            SyncEngine::open_with_endpoint(config, fixture.endpoint.clone()).unwrap();
        assert_eq!(reopened.sets()[0].mode, SyncMode::ReceiveOnly);
        assert_eq!(
            reopened.load_manifest(&set.id).unwrap().entries[FILE],
            deletion
        );
        assert_eq!(reopened.sync(&set.id).await.unwrap().changed(), 0);
        assert!(!set.local_root.join(FILE).exists());
    })
    .await;
}

#[tokio::test]
async fn receive_only_real_engine_preserves_local_edit_before_fetching_new_payload() {
    with_fixture(|fixture| async move {
        let (mut engine, set, config) = fixture.attach().await;
        engine.sync(&set.id).await.unwrap();
        let local_edit = b"Owned local edit must survive the remote revision";
        std::fs::write(set.local_root.join(FILE), local_edit).unwrap();
        let accepted = engine.load_manifest(&set.id).unwrap();
        let config_before = std::fs::read(config.join("config.json")).unwrap();
        let before_reads = fixture.remote.lock().unwrap().file_reads;
        let new_bytes = data(29);
        let remote_revision = entry(&new_bytes, 300);
        {
            let mut remote = fixture.remote.lock().unwrap();
            remote.add_objects(&remote_revision, &new_bytes);
            remote.append(remote_revision);
        }
        let error = engine.sync(&set.id).await.unwrap_err();
        assert!(matches!(error, Error::SyncModeConflict { mode: SyncMode::ReceiveOnly, ref path } if path == FILE), "{error}");
        assert_eq!(std::fs::read(set.local_root.join(FILE)).unwrap(), local_edit);
        assert_eq!(fixture.remote.lock().unwrap().file_reads, before_reads, "blocked plan fetched a new payload");
        assert_eq!(engine.load_manifest(&set.id).unwrap(), accepted);
        assert_eq!(std::fs::read(config.join("config.json")).unwrap(), config_before);
        drop(engine);
        let mut reopened = SyncEngine::open_with_endpoint(config, fixture.endpoint.clone()).unwrap();
        assert!(matches!(reopened.sync(&set.id).await, Err(Error::SyncModeConflict { mode: SyncMode::ReceiveOnly, ref path }) if path == FILE));
        assert_eq!(std::fs::read(set.local_root.join(FILE)).unwrap(), local_edit);
        assert_eq!(reopened.load_manifest(&set.id).unwrap(), accepted);
        assert_eq!(fixture.remote.lock().unwrap().file_reads, before_reads);
        assert!(reopened.sets()[0].preserved_copies.is_empty());
    }).await;
}

#[tokio::test]
async fn completion_is_finalized_local_evidence_not_a_disabled_or_failed_run() {
    with_fixture(|fixture| async move {
        let (mut engine, set, config) = fixture.attach().await;
        let result = engine
            .sync_expected_observed_completion(&set, &mut |_| {})
            .await
            .unwrap();
        let completion = result
            .completed
            .expect("enabled finalized run has evidence");
        assert_eq!(result.report.downloaded, 1);
        assert_eq!(completion.downloaded, 1);
        assert_eq!(
            completion.mode,
            centeral_sdk::managed_sync::ManagedSyncMode::ReceiveOnly
        );
        assert_eq!(completion.logical_entries, 1);
        assert_eq!(std::fs::read(set.local_root.join(FILE)).unwrap(), data(3));
        let accepted = engine.load_manifest(&set.id).unwrap();
        assert_eq!(
            Some(completion.clone()),
            completed_run::completion(APP_ID, &set, &resources(), &accepted, &result.report)
        );
        let reopened = SyncEngine::open_with_endpoint(config, fixture.endpoint.clone()).unwrap();
        assert_eq!(reopened.load_manifest(&set.id).unwrap(), accepted);
        assert!(reopened.sets()[0].last_sync_ms.is_some());
        drop(reopened);

        // A new advertised object is absent: real data work fails and cannot
        // produce successful completion evidence or overwrite the accepted view.
        fixture.remote.lock().unwrap().append(entry(&data(29), 300));
        let expected = engine.sets()[0].clone();
        assert!(
            engine
                .sync_expected_observed_completion(&expected, &mut |_| {})
                .await
                .is_err()
        );
        assert_eq!(engine.load_manifest(&set.id).unwrap(), accepted);
        assert_eq!(std::fs::read(set.local_root.join(FILE)).unwrap(), data(3));

        let expected = engine.sets()[0].clone();
        engine.set_enabled_expected(&expected, false).unwrap();
        let disabled = engine.sets()[0].clone();
        let before = {
            let remote = fixture.remote.lock().unwrap();
            (
                remote.file_reads,
                remote.snapshot_reads,
                remote.log_reads,
                remote.access_reads,
            )
        };
        let result = engine
            .sync_expected_observed_completion(&disabled, &mut |_| {})
            .await
            .unwrap();
        assert_eq!(result.report, SyncReport::default());
        assert_eq!(result.completed, None);
        let remote = fixture.remote.lock().unwrap();
        assert_eq!(
            before,
            (
                remote.file_reads,
                remote.snapshot_reads,
                remote.log_reads,
                remote.access_reads
            )
        );
    })
    .await;
}
