//! Filesystem/routing tests with a typed in-memory managed transport.
//! These do not qualify Provider authorization, leases, networking or scheduling.
#![cfg(any(unix, windows))]

use super::*;
use crate::managed_data::{DataFuture, ManagedDataTransport};
use crate::managed_existing::{ManagedExistingEngine, ManagedLocalClosure};
use centeral_sdk::ValueRange;
use centeral_sdk::managed_sync::{
    ManagedFolderDescriptor, ManagedSyncBundle, ManagedSyncIntent, ManagedSyncMode,
    ManagedSyncOperationId, ManagedSyncRequestRecord, ManagedSyncStatus,
};
use centeral_sdk::protocol::{ResourceAccessRecord, ResourceKey, ResourceKind, ResourceRecord};
use std::path::Path;
use std::sync::{Arc, Mutex};

const APP: &str = "org.example.managed-folders-test";
const SET: &str = "11111111111111111111111111111111";
const INSTANCE: &str = "22222222222222222222222222222222";
const CHANGED: &str = "33333333333333333333333333333333";

#[derive(Default, Clone, Debug, PartialEq, Eq)]
struct Calls {
    bundles: usize,
    gets: Vec<String>,
    puts: Vec<(String, Vec<u8>)>,
    manifest_pages: usize,
    log_reads: usize,
    appends: Vec<Vec<u8>>,
}
impl Calls {
    fn no_data(&self) -> bool {
        self.gets.is_empty()
            && self.puts.is_empty()
            && self.manifest_pages == 0
            && self.log_reads == 0
            && self.appends.is_empty()
    }
}
struct Memory {
    bundle: ManagedSyncBundle,
    files: BTreeMap<String, Vec<u8>>,
    manifest: Option<Vec<u8>>,
    entries: Vec<Vec<u8>>,
    calls: Calls,
    revoke_after_get: bool,
    fail_manifest: bool,
}
struct Transport(Mutex<Memory>);
impl Transport {
    fn new(mode: ManagedSyncMode) -> Arc<Self> {
        let resources = [
            ResourceKind::Hyperdrive,
            ResourceKind::KeyValue,
            ResourceKind::AppendOnlyLog,
        ]
        .into_iter()
        .zip(["files", "manifest", "entries"])
        .enumerate()
        .map(|(index, (kind, suffix))| ResourceRecord {
            key: ResourceKey {
                app_id: APP.into(),
                resource_id: format!("sync/{SET}/{suffix}"),
            },
            display_name: "Managed fixture".into(),
            kind,
            public_key: format!("{:064x}", index + 1),
            metadata: BTreeMap::from([
                ("centeralsync.set_id".into(), SET.into()),
                ("centeralsync.alpha".into(), "true".into()),
                ("centeralsync.name".into(), "Managed fixture".into()),
            ]),
        })
        .collect::<Vec<_>>();
        let approval = ManagedSyncRequestRecord {
            app_id: APP.into(),
            operation_id: ManagedSyncOperationId {
                namespace: "4".repeat(32),
                sequence: 1,
            },
            intent: ManagedSyncIntent {
                expected_account: "a".repeat(64),
                descriptor: ManagedFolderDescriptor::CenteralSyncV1 {
                    set_id: SET.into(),
                    name: "Managed fixture".into(),
                },
                expected_bundle: resources.clone(),
                suggested_name: "Managed fixture".into(),
            },
            revision: 1,
            status: ManagedSyncStatus::Approved,
            attachment_id: Some("5".repeat(32)),
            selected_mode: Some(mode),
        };
        approval.intent.validate_for(APP).unwrap();
        let access = resources
            .iter()
            .map(|resource| ResourceAccessRecord {
                key: resource.key.clone(),
                public_key: resource.public_key.clone(),
                can_read: true,
                can_write: mode != ManagedSyncMode::ReceiveOnly,
                grants: Vec::new(),
            })
            .collect();
        Arc::new(Self(Mutex::new(Memory {
            bundle: ManagedSyncBundle {
                approval,
                provider_instance: INSTANCE.into(),
                resources,
                access,
            },
            files: BTreeMap::new(),
            manifest: None,
            entries: Vec::new(),
            calls: Calls::default(),
            revoke_after_get: false,
            fail_manifest: false,
        })))
    }
    fn approval(&self) -> ManagedSyncRequestRecord {
        self.0.lock().unwrap().bundle.approval.clone()
    }
    fn calls(&self) -> Calls {
        self.0.lock().unwrap().calls.clone()
    }
    fn clear_calls(&self) {
        self.0.lock().unwrap().calls = Calls::default();
    }
    fn remote_file(&self, path: &str, bytes: &[u8]) {
        let entry = ManifestEntry {
            content_hash: hex::encode(Sha256::digest(bytes)),
            size: bytes.len() as u64,
            modified_ms: 1000,
            deleted: false,
            origin: "11111111-1111-4111-8111-111111111111".into(),
            chunks: 1,
            object_key: None,
        };
        let manifest = Manifest {
            entries: BTreeMap::from([(path.into(), entry.clone())]),
        };
        validate_manifest(&manifest).unwrap();
        let mut memory = self.0.lock().unwrap();
        memory
            .files
            .insert(chunk_path(path, &entry, 0), bytes.to_vec());
        memory.manifest = Some(serde_json::to_vec(&manifest).unwrap());
    }
    fn set_approval(&self, approval: ManagedSyncRequestRecord) {
        let writable = approval.selected_mode != Some(ManagedSyncMode::ReceiveOnly);
        let mut memory = self.0.lock().unwrap();
        memory.bundle.approval = approval;
        for access in &mut memory.bundle.access {
            access.can_write = writable;
        }
    }
}
impl ManagedDataTransport for Transport {
    fn bundle(&self) -> DataFuture<'_, ManagedSyncBundle> {
        Box::pin(async move {
            let mut memory = self.0.lock().unwrap();
            memory.calls.bundles += 1;
            Ok(memory.bundle.clone())
        })
    }
    fn file_get<'a>(&'a self, path: &'a str) -> DataFuture<'a, Option<Vec<u8>>> {
        Box::pin(async move {
            let mut memory = self.0.lock().unwrap();
            memory.calls.gets.push(path.into());
            let value = memory.files.get(path).cloned();
            if memory.revoke_after_get {
                for access in &mut memory.bundle.access {
                    access.can_read = false;
                }
            }
            Ok(value)
        })
    }
    fn file_put<'a>(&'a self, path: &'a str, bytes: Vec<u8>) -> DataFuture<'a, ()> {
        Box::pin(async move {
            let mut memory = self.0.lock().unwrap();
            memory.calls.puts.push((path.into(), bytes.clone()));
            memory.files.insert(path.into(), bytes);
            Ok(())
        })
    }
    fn manifest_get_range<'a>(
        &'a self,
        offset: u64,
        length: u32,
        expected_hash: Option<&'a str>,
    ) -> DataFuture<'a, ValueRange> {
        Box::pin(async move {
            let mut memory = self.0.lock().unwrap();
            memory.calls.manifest_pages += 1;
            if memory.fail_manifest {
                return Err(centeral_sdk::Error::Protocol(
                    "fixture manifest unavailable".into(),
                ));
            }
            let Some(bytes) = &memory.manifest else {
                return Ok(ValueRange {
                    value: None,
                    content_hash: None,
                    total_size: 0,
                });
            };
            let hash = hex::encode(Sha256::digest(bytes));
            if expected_hash.is_some_and(|expected| expected != hash) || offset > bytes.len() as u64
            {
                return Err(centeral_sdk::Error::Protocol(
                    "fixture snapshot changed".into(),
                ));
            }
            let start = offset as usize;
            let end = start.saturating_add(length as usize).min(bytes.len());
            Ok(ValueRange {
                value: Some(bytes[start..end].to_vec()),
                content_hash: Some(hash),
                total_size: bytes.len() as u64,
            })
        })
    }
    fn entries_read(&self, start: u64, limit: u32) -> DataFuture<'_, Vec<Vec<u8>>> {
        Box::pin(async move {
            let mut memory = self.0.lock().unwrap();
            memory.calls.log_reads += 1;
            Ok(memory
                .entries
                .iter()
                .skip(usize::try_from(start).unwrap())
                .take(limit as usize)
                .cloned()
                .collect())
        })
    }
    fn entries_append(&self, entry: Vec<u8>) -> DataFuture<'_, ()> {
        Box::pin(async move {
            let mut memory = self.0.lock().unwrap();
            memory.calls.appends.push(entry.clone());
            memory.entries.push(entry);
            Ok(())
        })
    }
}

struct Fixture {
    _directory: tempfile::TempDir,
    config: PathBuf,
    folder: PathBuf,
    transport: Arc<Transport>,
}
impl Fixture {
    fn new(mode: ManagedSyncMode) -> Self {
        let directory = tempfile::tempdir().unwrap();
        // Resolve only the owned fixture base (macOS may spell it via /var).
        let base = directory.path().canonicalize().unwrap();
        let folder = base.join("folder");
        std::fs::create_dir(&folder).unwrap();
        Self {
            config: base.join("managed-state"),
            folder,
            transport: Transport::new(mode),
            _directory: directory,
        }
    }
    async fn open(&self) -> Result<ManagedExistingEngine> {
        ManagedExistingEngine::open(
            self.config.clone(),
            self.folder.clone(),
            self.transport.approval(),
            INSTANCE.into(),
            self.transport.clone(),
        )
        .await
    }
}
fn saved_tree(path: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, at: &Path, output: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(at).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            assert!(!kind.is_symlink());
            if kind.is_dir() {
                walk(root, &entry.path(), output);
            } else {
                output.insert(
                    entry.path().strip_prefix(root).unwrap().into(),
                    std::fs::read(entry.path()).unwrap(),
                );
            }
        }
    }
    let mut output = BTreeMap::new();
    if path.exists() {
        walk(path, path, &mut output);
    }
    output
}
fn rejected(error: Error) {
    assert!(
        matches!(&error, Error::Centeral(message) if message == "This managed folder's approval, Provider, resource access or saved attachment changed. Existing local data and recovery records have been kept."),
        "unexpected rejection: {error}"
    );
}

#[tokio::test]
async fn managed_receive_only_downloads_verified_bytes_without_remote_writes() {
    let fixture = Fixture::new(ManagedSyncMode::ReceiveOnly);
    let bytes = b"actual remote bytes, including \0 and \xff";
    fixture.transport.remote_file("remote.txt", bytes);
    let mut engine = fixture.open().await.unwrap();
    let expected = engine.attachment().clone();
    fixture.transport.clear_calls();
    engine.sync_expected(&expected).await.unwrap();
    assert_eq!(
        std::fs::read(fixture.folder.join("remote.txt")).unwrap(),
        bytes
    );
    let calls = fixture.transport.calls();
    assert_eq!(calls.gets.len(), 1);
    assert!(calls.manifest_pages > 0 && calls.log_reads > 0);
    assert!(calls.puts.is_empty() && calls.appends.is_empty());
    let completed = engine.attachment().clone();
    assert!(completed.last_sync_ms.is_some());
    drop(engine);
    let saved = saved_tree(&fixture.config);
    let reopened = fixture.open().await.unwrap();
    assert_eq!(reopened.attachment(), &completed);
    assert_eq!(saved_tree(&fixture.config), saved);
}

#[tokio::test]
async fn managed_send_receive_routes_actual_file_and_log_bytes() {
    let fixture = Fixture::new(ManagedSyncMode::SendReceive);
    let bytes = b"only this application's local file bytes";
    std::fs::write(fixture.folder.join("local.txt"), bytes).unwrap();
    let mut engine = fixture.open().await.unwrap();
    let expected = engine.attachment().clone();
    fixture.transport.clear_calls();
    engine.sync_expected(&expected).await.unwrap();
    let calls = fixture.transport.calls();
    assert_eq!(calls.puts.len(), 1);
    assert_eq!(calls.puts[0].1, bytes);
    assert!(!calls.appends.is_empty());
    assert!(calls.gets.is_empty());
    // A second real engine consumes the bytes/log emitted by the first; this
    // checks the existing entry encoding and immutable chunk routing together.
    let receiver = tempfile::tempdir().unwrap();
    let receiver_base = receiver.path().canonicalize().unwrap();
    let folder = receiver_base.join("folder");
    std::fs::create_dir(&folder).unwrap();
    let mut second = ManagedExistingEngine::open(
        receiver_base.join("state"),
        folder.clone(),
        fixture.transport.approval(),
        INSTANCE.into(),
        fixture.transport.clone(),
    )
    .await
    .unwrap();
    let expected = second.attachment().clone();
    second.sync_expected(&expected).await.unwrap();
    assert_eq!(std::fs::read(folder.join("local.txt")).unwrap(), bytes);
}

#[tokio::test]
async fn managed_send_only_uploads_then_pauses_on_newer_remote_content() {
    let fixture = Fixture::new(ManagedSyncMode::SendOnly);
    let local_bytes = b"send-only local original";
    let path = fixture.folder.join("local.txt");
    std::fs::write(&path, local_bytes).unwrap();
    let mut engine = fixture.open().await.unwrap();
    let expected = engine.attachment().clone();
    fixture.transport.clear_calls();
    engine.sync_expected(&expected).await.unwrap();
    let initial = fixture.transport.calls();
    assert_eq!(initial.puts.len(), 1);
    assert_eq!(initial.puts[0].1, local_bytes);
    assert!(!initial.appends.is_empty());
    assert!(initial.gets.is_empty());

    let baseline_path = fixture.config.join("state").join(format!("{SET}.json"));
    let saved_baseline = std::fs::read(&baseline_path).unwrap();
    let baseline: Manifest = serde_json::from_slice(&saved_baseline).unwrap();
    let completed = engine.attachment().clone();
    let local_before = saved_tree(&fixture.folder);
    let modified_before = std::fs::metadata(&path).unwrap().modified().unwrap();
    let remote_bytes = b"a newer remote edit must not replace local bytes";
    let mut remote = baseline.entries.get("local.txt").unwrap().clone();
    remote.content_hash = hex::encode(Sha256::digest(remote_bytes));
    remote.size = remote_bytes.len() as u64;
    remote.modified_ms = next_revision(remote.modified_ms).unwrap();
    remote.origin = "22222222-2222-4222-8222-222222222222".into();
    remote.chunks = 1;
    remote.object_key = None;
    validate_manifest(&Manifest {
        entries: BTreeMap::from([("local.txt".into(), remote.clone())]),
    })
    .unwrap();
    {
        let mut memory = fixture.transport.0.lock().unwrap();
        memory
            .files
            .insert(chunk_path("local.txt", &remote, 0), remote_bytes.to_vec());
        // Keep the original upload log and append a genuine newer entry using
        // the format the real engine already publishes and consumes.
        memory.entries.push(
            serde_json::to_vec(&EntryRecord {
                path: "local.txt".into(),
                entry: remote,
            })
            .unwrap(),
        );
    }
    fixture.transport.clear_calls();
    let error = engine.sync_expected(&completed).await.unwrap_err();
    assert!(
        matches!(error, Error::SyncModeConflict { mode: SyncMode::SendOnly, ref path } if path == "local.txt"),
        "wrong send-only failure: {error}"
    );
    let rejected_calls = fixture.transport.calls();
    assert!(
        rejected_calls.log_reads > 0,
        "must consume the newer remote log"
    );
    assert!(rejected_calls.gets.is_empty());
    assert!(rejected_calls.puts.is_empty() && rejected_calls.appends.is_empty());
    assert_eq!(saved_tree(&fixture.folder), local_before);
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        modified_before
    );
    assert_eq!(std::fs::read(&baseline_path).unwrap(), saved_baseline);
    assert_eq!(engine.attachment(), &completed);
    assert_eq!(
        engine.local_closure_status().unwrap(),
        ManagedLocalClosure::Settled
    );
}

#[tokio::test]
async fn managed_store_is_not_an_ordinary_app_store_and_rejects_changed_binding() {
    let fixture = Fixture::new(ManagedSyncMode::ReceiveOnly);
    let engine = fixture.open().await.unwrap();
    let expected = engine.attachment().clone();
    drop(engine);
    let saved = saved_tree(&fixture.config);
    assert!(SyncEngine::open(fixture.config.clone()).is_err());
    let app = ApplicationScope::new(APP, "Ordinary consumer").unwrap();
    assert!(SyncEngine::open_for_application(app, fixture.config.clone()).is_err());
    assert_eq!(saved_tree(&fixture.config), saved);
    let mut changed = fixture.transport.approval();
    changed.revision += 1;
    fixture.transport.set_approval(changed);
    rejected(
        fixture
            .open()
            .await
            .err()
            .expect("changed revision must require explicit rebind"),
    );
    assert_eq!(saved_tree(&fixture.config), saved);
    let mut original = fixture.transport.approval();
    original.revision -= 1;
    fixture.transport.set_approval(original);
    assert_eq!(fixture.open().await.unwrap().attachment(), &expected);
}

fn pending_recase(fixture: &Fixture) {
    std::fs::create_dir(fixture.folder.join("Docs")).unwrap();
    std::fs::write(
        fixture.folder.join("Docs/note.txt"),
        b"preserve this pending recovery",
    )
    .unwrap();
    let root = storage::directory(&fixture.folder, false).unwrap();
    let state = storage::directory(&fixture.config.join("state"), true).unwrap();
    recase::Journal::begin(
        &root,
        &state,
        &format!("recase-{SET}.json"),
        "Docs".into(),
        "docs".into(),
    )
    .unwrap();
}

#[tokio::test]
async fn managed_changed_live_binding_stops_before_recovery_or_data() {
    for change in ["app", "record", "generation", "access", "approval"] {
        let fixture = Fixture::new(ManagedSyncMode::ReceiveOnly);
        let mut engine = fixture.open().await.unwrap();
        let expected = engine.attachment().clone();
        pending_recase(&fixture);
        let saved = saved_tree(&fixture.config);
        let local = saved_tree(&fixture.folder);
        fixture.transport.clear_calls();
        {
            let mut memory = fixture.transport.0.lock().unwrap();
            match change {
                "app" => memory.bundle.approval.app_id = "org.example.different".into(),
                "record" => memory.bundle.resources[0].public_key = "f".repeat(64),
                "generation" => memory.bundle.provider_instance = CHANGED.into(),
                "access" => memory.bundle.access[0].can_read = false,
                "approval" => memory.bundle.approval.status = ManagedSyncStatus::Paused,
                _ => unreachable!(),
            }
        }
        rejected(engine.sync_expected(&expected).await.unwrap_err());
        assert_eq!(
            engine.local_closure_status().unwrap(),
            ManagedLocalClosure::RecoveryPending
        );
        assert!(
            fixture.transport.calls().no_data(),
            "{change}: unexpected data dispatch"
        );
        assert_eq!(
            saved_tree(&fixture.config),
            saved,
            "{change}: recovery receipts changed"
        );
        assert_eq!(
            saved_tree(&fixture.folder),
            local,
            "{change}: local recovery ran"
        );
        let spellings = std::fs::read_dir(&fixture.folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert!(spellings.contains(&std::ffi::OsString::from("Docs")));
        assert!(!spellings.contains(&std::ffi::OsString::from("docs")));
    }
}

#[tokio::test]
async fn managed_revocation_after_file_get_prevents_local_publication() {
    let fixture = Fixture::new(ManagedSyncMode::ReceiveOnly);
    fixture
        .transport
        .remote_file("not-published.txt", b"valid remote bytes");
    let mut engine = fixture.open().await.unwrap();
    let expected = engine.attachment().clone();
    fixture.transport.clear_calls();
    fixture.transport.0.lock().unwrap().revoke_after_get = true;
    let error = engine.sync_expected(&expected).await.unwrap_err();
    assert!(
        error.to_string().contains("managed folder's approval"),
        "{error}"
    );
    let calls = fixture.transport.calls();
    assert_eq!(
        calls.gets.len(),
        1,
        "must reach the real download before revocation"
    );
    assert!(calls.puts.is_empty() && calls.appends.is_empty());
    assert!(!fixture.folder.join("not-published.txt").exists());
    assert_eq!(
        engine.local_closure_status().unwrap(),
        ManagedLocalClosure::Settled
    );
    assert_eq!(
        std::fs::read_dir(&fixture.folder).unwrap().count(),
        0,
        "download temporary must close normally"
    );
}

#[tokio::test]
async fn managed_explicit_rebind_preserves_baseline_and_supports_exact_target_retry() {
    let fixture = Fixture::new(ManagedSyncMode::ReceiveOnly);
    fixture
        .transport
        .remote_file("remote.txt", b"baseline bytes");
    let mut engine = fixture.open().await.unwrap();
    let expected = engine.attachment().clone();
    engine.sync_expected(&expected).await.unwrap();
    let completed = engine.attachment().clone();
    let previous = fixture.transport.approval();
    drop(engine);
    let state = saved_tree(&fixture.config.join("state"));
    assert!(state.contains_key(&PathBuf::from(format!("{SET}.json"))));
    let local = saved_tree(&fixture.folder);
    let mut next = previous.clone();
    next.revision += 2; // The trusted runtime observed pause, then a new approval.
    fixture.transport.set_approval(next.clone());
    let mut rebound = ManagedExistingEngine::rebind_saved(
        fixture.config.clone(),
        fixture.folder.clone(),
        previous.clone(),
        next.clone(),
        INSTANCE.into(),
        fixture.transport.clone(),
    )
    .await
    .unwrap();
    assert_eq!(rebound.attachment(), &completed);
    assert_eq!(saved_tree(&fixture.config.join("state")), state);
    assert_eq!(saved_tree(&fixture.folder), local);
    // A reported sync failure after the new envelope is saved must not cause an
    // exact-target retry to discard baseline or recreate the attachment.
    fixture.transport.0.lock().unwrap().fail_manifest = true;
    let snapshot = rebound.attachment().clone();
    assert!(
        rebound
            .sync_expected(&snapshot)
            .await
            .unwrap_err()
            .to_string()
            .contains("fixture manifest unavailable")
    );
    drop(rebound);
    let before_retry = saved_tree(&fixture.config);
    let retried = ManagedExistingEngine::rebind_saved(
        fixture.config.clone(),
        fixture.folder.clone(),
        previous,
        next,
        INSTANCE.into(),
        fixture.transport.clone(),
    )
    .await
    .unwrap();
    assert_eq!(retried.attachment(), &completed);
    assert_eq!(saved_tree(&fixture.config), before_retry);
    drop(retried);
    assert_eq!(fixture.open().await.unwrap().attachment(), &completed);
    assert_eq!(saved_tree(&fixture.folder), local);
}

#[tokio::test]
async fn managed_mode_rebind_keeps_pending_recase_and_applied_receipts() {
    for pending in ["recase", "applied"] {
        let fixture = Fixture::new(ManagedSyncMode::SendReceive);
        let engine = fixture.open().await.unwrap();
        if pending == "recase" {
            pending_recase(&fixture);
        } else {
            std::fs::write(fixture.folder.join("keep.txt"), b"pending original").unwrap();
            let root = storage::directory(&fixture.folder, false).unwrap();
            let state = storage::directory(&fixture.config.join("state"), true).unwrap();
            let baseline = scan_directory(&root, "33333333-3333-4333-8333-333333333333").unwrap();
            storage::atomic_write(
                &state,
                &format!("{SET}.json"),
                &serde_json::to_vec(&baseline).unwrap(),
            )
            .unwrap();
            let original = baseline.entries.get("keep.txt").unwrap();
            let mut deleted = original.clone();
            deleted.deleted = true;
            deleted.content_hash.clear();
            deleted.size = 0;
            deleted.chunks = 0;
            deleted.object_key = None;
            deleted.modified_ms += 1;
            let mut progress = applied::Progress::open(&state, SET, &root, &baseline).unwrap();
            progress
                .begin(
                    &root,
                    "keep.txt",
                    "keep.txt",
                    Some(original),
                    &deleted,
                    None,
                )
                .unwrap();
            drop(progress);
            assert!(applied::has_pending(&state, SET).unwrap());
        }
        assert_eq!(
            engine.local_closure_status().unwrap(),
            ManagedLocalClosure::RecoveryPending
        );
        drop(engine);
        let saved = saved_tree(&fixture.config);
        let local = saved_tree(&fixture.folder);
        let previous = fixture.transport.approval();
        let mut next = previous.clone();
        next.revision += 1;
        next.selected_mode = Some(ManagedSyncMode::ReceiveOnly);
        fixture.transport.set_approval(next.clone());
        fixture.transport.clear_calls();
        let error = ManagedExistingEngine::rebind_saved(
            fixture.config.clone(),
            fixture.folder.clone(),
            previous,
            next,
            INSTANCE.into(),
            fixture.transport.clone(),
        )
        .await
        .err()
        .expect("pending recovery must reject mode change");
        if pending == "applied" {
            assert!(
                matches!(&error, Error::Centeral(message) if message == "Finish pending folder recovery before changing sync mode. All recovery data has been kept."),
                "wrong applied recovery failure: {error}"
            );
        } else {
            rejected(error);
        }
        assert!(fixture.transport.calls().no_data());
        assert_eq!(
            saved_tree(&fixture.config),
            saved,
            "{pending}: recovery/config changed"
        );
        assert_eq!(
            saved_tree(&fixture.folder),
            local,
            "{pending}: folder changed"
        );
    }
}

/// Comparison-only fixture. This is deliberately not a Provider/runtime token;
/// tests below qualify only core recovery routing and real local filesystem work.
struct RecoveryWitness {
    binding: ManagedRecoveryBinding,
    validations: std::cell::Cell<usize>,
}
impl RecoveryWitness {
    fn new(approval: ManagedSyncRequestRecord, provider_instance: &str) -> Self {
        Self {
            binding: ManagedRecoveryBinding {
                approval,
                provider_instance: provider_instance.into(),
            },
            validations: std::cell::Cell::new(0),
        }
    }
}
impl ManagedRecoveryAuthority for RecoveryWitness {
    fn validate(&self) -> centeral_sdk::Result<ManagedRecoveryBinding> {
        self.validations.set(self.validations.get() + 1);
        Ok(self.binding.clone())
    }
}

fn assert_completed_recase(fixture: &Fixture) {
    let spellings = std::fs::read_dir(&fixture.folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    assert!(spellings.contains(&std::ffi::OsString::from("docs")));
    assert!(!spellings.contains(&std::ffi::OsString::from("Docs")));
    assert_eq!(
        std::fs::read(fixture.folder.join("docs/note.txt")).unwrap(),
        b"preserve this pending recovery"
    );
    let state = storage::directory(&fixture.config.join("state"), false).unwrap();
    assert!(
        recase::Journal::load(&state, &format!("recase-{SET}.json"))
            .unwrap()
            .is_none()
    );
    assert!(!applied::has_pending(&state, SET).unwrap());
    // Recase records its completed rebase in the actual applied journal. Local
    // recovery must not manufacture Finish/clear as if a new sync had completed.
    let retained = state.read(format!("applied-{SET}.json")).unwrap();
    let decoded = applied::decoded_journal_for_test(&retained).unwrap();
    assert!(decoded["pending"].is_null());
    assert!(decoded["finishing"].is_null());
}

#[tokio::test]
async fn managed_exclusive_local_recovery_rejects_wrong_witness_then_settles_recase() {
    let fixture = Fixture::new(ManagedSyncMode::ReceiveOnly);
    let mut engine = fixture.open().await.unwrap();
    let approval = fixture.transport.approval();
    pending_recase(&fixture);
    assert_eq!(
        engine.local_closure_status().unwrap(),
        ManagedLocalClosure::RecoveryPending
    );
    let saved = saved_tree(&fixture.config);
    let local = saved_tree(&fixture.folder);
    fixture.transport.clear_calls();
    let wrong = RecoveryWitness::new(approval.clone(), CHANGED);
    rejected(engine.recover_local(&wrong).unwrap_err());
    assert!(wrong.validations.get() > 0);
    assert_eq!(saved_tree(&fixture.config), saved);
    assert_eq!(saved_tree(&fixture.folder), local);
    assert_eq!(fixture.transport.calls(), Calls::default());

    let witness = RecoveryWitness::new(approval, INSTANCE);
    assert_eq!(
        engine.recover_local(&witness).unwrap(),
        ManagedLocalClosure::Settled
    );
    assert!(witness.validations.get() > 0);
    assert_completed_recase(&fixture);
    assert_eq!(
        engine.local_closure_status().unwrap(),
        ManagedLocalClosure::Settled
    );
    assert_eq!(fixture.transport.calls(), Calls::default());
    assert!(engine.attachment().last_sync_ms.is_none());
}

#[tokio::test]
async fn managed_saved_local_recovery_uses_old_binding_without_revoked_data_transport() {
    let fixture = Fixture::new(ManagedSyncMode::ReceiveOnly);
    let engine = fixture.open().await.unwrap();
    let original = fixture.transport.approval();
    pending_recase(&fixture);
    std::fs::write(fixture.folder.join("unrelated.txt"), b"leave this alone").unwrap();
    let root = storage::directory(&fixture.folder, false).unwrap();
    let baseline = scan_directory(&root, "44444444-4444-4444-8444-444444444444").unwrap();
    let state = storage::directory(&fixture.config.join("state"), false).unwrap();
    let baseline_bytes = serde_json::to_vec(&baseline).unwrap();
    storage::atomic_write(&state, &format!("{SET}.json"), &baseline_bytes).unwrap();
    let attachment = engine.attachment().clone();
    drop(engine);
    drop(root);
    drop(state);
    {
        let mut memory = fixture.transport.0.lock().unwrap();
        memory.bundle.provider_instance = CHANGED.into();
        memory.bundle.approval.status = ManagedSyncStatus::Stopped;
        for access in &mut memory.bundle.access {
            access.can_read = false;
            access.can_write = false;
        }
        memory.calls = Calls::default();
    }
    let witness = RecoveryWitness::new(original.clone(), CHANGED);
    assert_eq!(
        ManagedExistingEngine::recover_saved_local(
            fixture.config.clone(),
            fixture.folder.clone(),
            original,
            CHANGED,
            &witness,
        )
        .unwrap(),
        ManagedLocalClosure::Settled
    );
    assert!(witness.validations.get() > 0);
    assert_eq!(fixture.transport.calls(), Calls::default());
    assert_completed_recase(&fixture);
    assert_eq!(
        std::fs::read(fixture.config.join("state").join(format!("{SET}.json"))).unwrap(),
        baseline_bytes,
        "local repair must not advance the accepted baseline"
    );
    assert_eq!(
        std::fs::read(fixture.folder.join("unrelated.txt")).unwrap(),
        b"leave this alone"
    );
    // Restore only our comparison fixture after proving recovery did not need it;
    // ordinary reopen then shows the old attachment and no invented sync time.
    fixture
        .transport
        .set_approval(witness.binding.approval.clone());
    {
        let mut memory = fixture.transport.0.lock().unwrap();
        memory.bundle.provider_instance = INSTANCE.into();
        for access in &mut memory.bundle.access {
            access.can_read = true;
        }
    }
    assert_eq!(fixture.open().await.unwrap().attachment(), &attachment);
}

#[tokio::test]
async fn managed_interrupted_rebind_recovery_selects_only_persisted_old_or_next_record() {
    for installed in ["old", "next", "third"] {
        let fixture = Fixture::new(ManagedSyncMode::ReceiveOnly);
        let engine = fixture.open().await.unwrap();
        let previous = fixture.transport.approval();
        let mut next = previous.clone();
        next.revision += 1;
        // Persist the entire explicit intent before attempting rebind. Recovery
        // reloads these records; it never guesses a predecessor revision.
        let intent_path = fixture._directory.path().join("owned-rebind-intent.json");
        let intent_bytes = serde_json::to_vec(&(previous.clone(), next.clone())).unwrap();
        std::fs::write(&intent_path, &intent_bytes).unwrap();
        drop(engine);
        if installed == "old" {
            pending_recase(&fixture);
        } else {
            let mut target = next.clone();
            if installed == "third" {
                target.revision += 1;
            }
            fixture.transport.set_approval(target.clone());
            let published = ManagedExistingEngine::rebind_saved(
                fixture.config.clone(),
                fixture.folder.clone(),
                previous.clone(),
                target.clone(),
                INSTANCE.into(),
                fixture.transport.clone(),
            )
            .await
            .unwrap();
            assert_eq!(published.approval(), &target);
            // Model a caller retaining its intent without observing completion:
            // the public rebind actually saved the target, then its handle drops.
            // This is not injected IPC reply loss or an fsync-failure test.
            drop(published);
        }
        let saved = saved_tree(&fixture.config);
        let local = saved_tree(&fixture.folder);
        let saved_config = std::fs::read(fixture.config.join("managed-config.json")).unwrap();
        let (retained_previous, retained_next): (
            ManagedSyncRequestRecord,
            ManagedSyncRequestRecord,
        ) = serde_json::from_slice(&std::fs::read(&intent_path).unwrap()).unwrap();
        assert_eq!(retained_previous, previous);
        assert_eq!(retained_next, next);
        let witness = RecoveryWitness::new(retained_next.clone(), CHANGED);
        fixture.transport.clear_calls();
        let result = ManagedExistingEngine::recover_rebind_local(
            fixture.config.clone(),
            fixture.folder.clone(),
            retained_previous,
            retained_next,
            CHANGED,
            &witness,
        );
        assert!(witness.validations.get() > 0);
        assert_eq!(fixture.transport.calls(), Calls::default());
        assert_eq!(std::fs::read(&intent_path).unwrap(), intent_bytes);
        assert_eq!(
            std::fs::read(fixture.config.join("managed-config.json")).unwrap(),
            saved_config,
            "{installed}: recovery must not publish an approval revision"
        );
        if installed == "third" {
            rejected(result.unwrap_err());
            assert_eq!(saved_tree(&fixture.config), saved);
            assert_eq!(saved_tree(&fixture.folder), local);
        } else {
            let recovered = result.unwrap();
            assert_eq!(recovered.closure, ManagedLocalClosure::Settled);
            assert_eq!(
                recovered.saved_approval,
                if installed == "old" { previous } else { next }
            );
            if installed == "old" {
                assert_completed_recase(&fixture);
            } else {
                assert_eq!(saved_tree(&fixture.config), saved);
                assert_eq!(saved_tree(&fixture.folder), local);
            }
        }
    }
}
