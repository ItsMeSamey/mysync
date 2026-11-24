//! Real local Provider / main managed executor regression. No rendered UI or
//! timer subscription is exercised: Tick is delivered explicitly. The caller is
//! an actual child of this same test binary, not a dropped in-process Client.
use super::*;
use centeral::service::{self, ServiceRuntime};
use centeral_sdk::{
    Client,
    managed_sync::{
        ManagedFolderDescriptor, ManagedSyncIntent, ManagedSyncOperationId,
        ManagedSyncRequestRecord, ManagedSyncStatus,
    },
    protocol::{ResourceKey, ResourceKind, ResourceRegistration},
    sync_point::{SyncPointDescriptor, SyncPointKind},
};
use centeralsync_core::{ManifestEntry, RootProof, SyncMode};
use futures::{FutureExt, StreamExt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    fs::OpenOptions,
    io::Write,
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Mutex, OnceLock},
    time::Duration,
};

const APP: &str = "org.example.centeral.managed-caller-exit-fixture";
const SET: &str = "9a733b815b3748978ec053b0b632d43e";
const NAME: &str = "Owned caller-exit folder";
const CHILD_FILTER: &str = "app::features::managed::caller_exit_tests::managed_caller_process";
const ENVELOPE_ENV: &str = "CENTERAL_OWNED_MANAGED_CALLER_ENVELOPE";
const NONCE_ENV: &str = "CENTERAL_OWNED_MANAGED_CALLER_NONCE";
const PREFIX: &str = "centeral-managed-caller-exit-";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u8,
    root: PathBuf,
    nonce: String,
    account: String,
    #[serde(default)]
    advertised_sync_point: bool,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CallerReply {
    nonce: String,
    account: String,
    child_pid: u32,
    record: ManagedSyncRequestRecord,
}
#[derive(Serialize, Deserialize)]
struct SavedIntent {
    operation: ManagedSyncOperationId,
    intent: ManagedSyncIntent,
}

fn error(error: impl std::fmt::Display) -> String {
    error.to_string()
}
fn account() -> String {
    "ab".repeat(32)
}
fn id(suffix: &str) -> String {
    format!("sync/{SET}/{suffix}")
}
fn require(condition: bool, message: &str) -> Result<(), String> {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}
fn create_json(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(error)?;
    file.write_all(&serde_json::to_vec(value).map_err(error)?)
        .map_err(error)?;
    file.sync_all().map_err(error)
}

/// Harmless in the ordinary suite: the exact child filter must receive both
/// fixture-only environment fields. No default endpoint/profile lookup exists.
#[tokio::test(flavor = "current_thread")]
async fn managed_caller_process() {
    let Some(path) = std::env::var_os(ENVELOPE_ENV) else {
        assert!(
            std::env::var_os(NONCE_ENV).is_none(),
            "partial caller fixture envelope"
        );
        return;
    };
    let nonce = std::env::var(NONCE_ENV).expect("complete caller fixture nonce");
    let path = PathBuf::from(path);
    let envelope: Envelope = serde_json::from_slice(&std::fs::read(&path).expect("owned envelope"))
        .expect("bounded fixture shape");
    assert_eq!(envelope.version, 1);
    assert_eq!(envelope.nonce, nonce);
    assert_eq!(nonce.len(), 32);
    assert!(
        nonce
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    );
    assert_eq!(envelope.account, account());
    assert!(envelope.root.is_absolute());
    assert_eq!(envelope.root.canonicalize().unwrap(), envelope.root);
    assert_eq!(
        envelope.root.parent(),
        Some(std::env::temp_dir().canonicalize().unwrap().as_path())
    );
    assert!(
        envelope
            .root
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(PREFIX)
    );
    assert_eq!(path, envelope.root.join("child-envelope.json"));
    assert!(
        !std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let endpoint = envelope.root.join("endpoint.json");
    assert!(
        !std::fs::symlink_metadata(&endpoint)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let outcome = tokio::time::timeout(Duration::from_secs(45), async {
        let client = Client::connect_to(APP, &endpoint).await.map_err(error)?;
        let client = client.pin_provider_generation().await.map_err(error)?;
        let observed = client.identity().await.map_err(error)?.0;
        require(
            observed == envelope.account,
            "fixture Provider account mismatch",
        )?;
        client
            .register_app("Owned caller-exit application", vec![])
            .await
            .map_err(error)?;
        let metadata = BTreeMap::from([
            ("centeralsync.set_id".into(), SET.into()),
            ("centeralsync.name".into(), NAME.into()),
            ("centeralsync.alpha".into(), "true".into()),
        ]);
        let descriptor = envelope.advertised_sync_point.then(|| SyncPointDescriptor {
            id: SET.into(),
            display_name: NAME.into(),
            kind: SyncPointKind::Folder,
            schema_version: 1,
            resources: ["files", "manifest", "entries"]
                .into_iter()
                .map(|suffix| ResourceKey {
                    app_id: APP.into(),
                    resource_id: id(suffix),
                })
                .collect(),
        });
        let mut bundle = Vec::new();
        for (suffix, kind) in [
            ("files", ResourceKind::Hyperdrive),
            ("manifest", ResourceKind::KeyValue),
            ("entries", ResourceKind::AppendOnlyLog),
        ] {
            let mut registration = ResourceRegistration {
                id: id(suffix),
                display_name: format!("{NAME} {suffix}"),
                kind,
                metadata: metadata.clone(),
            };
            if let Some(descriptor) = &descriptor {
                descriptor
                    .attach_to_registration(APP, &mut registration)
                    .map_err(error)?;
            }
            let registered = client
                .register_resource(
                    registration.id,
                    registration.display_name,
                    registration.kind,
                    registration.metadata,
                )
                .await
                .map_err(error)?;
            if let Some(descriptor) = &descriptor {
                require(
                    SyncPointDescriptor::from_resource(&registered)
                        .map_err(error)?
                        .as_ref()
                        == Some(descriptor),
                    "actual registered resource did not advertise the requested sync point",
                )?;
            }
            bundle.push(registered);
        }
        let saved = SavedIntent {
            operation: ManagedSyncOperationId {
                namespace: nonce.clone(),
                sequence: 1,
            },
            intent: ManagedSyncIntent {
                expected_account: envelope.account.clone(),
                descriptor: match descriptor {
                    Some(descriptor) => ManagedFolderDescriptor::SyncPointV1(descriptor),
                    None => ManagedFolderDescriptor::CenteralSyncV1 {
                        set_id: SET.into(),
                        name: NAME.into(),
                    },
                },
                expected_bundle: bundle,
                suggested_name: NAME.into(),
            },
        };
        create_json(&envelope.root.join("caller-intent.json"), &saved)?;
        let record = client
            .request_managed_folder_sync(saved.operation.clone(), saved.intent.clone())
            .await
            .map_err(error)?;
        require(
            record.status == ManagedSyncStatus::Pending,
            "caller request was not pending",
        )?;
        require(
            record.app_id == APP
                && record.operation_id == saved.operation
                && record.intent == saved.intent,
            "caller receipt changed immutable intent",
        )?;
        create_json(
            &envelope.root.join("caller-reply.json"),
            &CallerReply {
                nonce,
                account: envelope.account,
                child_pid: std::process::id(),
                record,
            },
        )?;
        Ok::<_, String>(())
    })
    .await;
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(error)) => panic!("owned caller SDK sequence failed: {error}"),
        Err(_) => panic!("owned caller SDK sequence deadline; caller outcome unknown"),
    }
}

// Exceptional wait errors retain the actual Child handle rather than pretending
// that dropping it closes a process. The outer test-process owner must reconcile
// this explicitly reported debt; no signals or replacement child are dispatched.
static CHILD_DEBT: OnceLock<Mutex<Vec<Child>>> = OnceLock::new();
struct Fixture {
    directory: Option<tempfile::TempDir>,
    root: PathBuf,
    child: Option<Child>,
    child_status: Option<ExitStatus>,
    preservation_reason: &'static str,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            let pid = child.id();
            CHILD_DEBT
                .get_or_init(|| Mutex::new(Vec::new()))
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(child);
            eprintln!(
                "Unconfirmed owned caller wait; retained child PID {pid}, fixture {}",
                self.root.display()
            );
        }
        if let Some(directory) = self.directory.take() {
            let retained = directory.keep();
            eprintln!(
                "Managed fixture retained ({}): {}",
                self.preservation_reason,
                retained.display()
            );
        }
    }
}
impl Fixture {
    fn new() -> Self {
        let directory = tempfile::Builder::new().prefix(PREFIX).tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        Self {
            directory: Some(directory),
            root,
            child: None,
            child_status: None,
            preservation_reason: "owned closure remains unconfirmed",
        }
    }
    async fn caller(&mut self) -> Result<ManagedSyncRequestRecord, String> {
        self.caller_with_sync_point(false).await
    }

    async fn caller_with_sync_point(
        &mut self,
        advertised_sync_point: bool,
    ) -> Result<ManagedSyncRequestRecord, String> {
        let nonce = hex::encode(rand::random::<[u8; 16]>());
        let envelope = Envelope {
            version: 1,
            root: self.root.clone(),
            nonce: nonce.clone(),
            account: account(),
            advertised_sync_point,
        };
        let path = self.root.join("child-envelope.json");
        create_json(&path, &envelope)?;
        let stdout = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.root.join("child.stdout"))
            .map_err(error)?;
        let stderr = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.root.join("child.stderr"))
            .map_err(error)?;
        self.child = Some(
            Command::new(std::env::current_exe().map_err(error)?)
                .args(["--exact", CHILD_FILTER, "--nocapture", "--test-threads=1"])
                .env(ENVELOPE_ENV, &path)
                .env(NONCE_ENV, &nonce)
                .stdin(Stdio::null())
                .stdout(stdout)
                .stderr(stderr)
                .spawn()
                .map_err(error)?,
        );
        let pid = self.child.as_ref().unwrap().id();
        let started_receipt_error = create_json(
            &self.root.join("child-started.json"),
            &serde_json::json!({"pid":pid,"nonce":nonce,"filter":CHILD_FILTER}),
        )
        .err();
        loop {
            match self.child.as_mut().unwrap().try_wait().map_err(error)? {
                Some(status) => {
                    self.child_status = Some(status);
                    self.child.take();
                    break;
                }
                None => tokio::time::sleep(Duration::from_millis(25)).await,
            }
        }
        if let Some(error) = started_receipt_error {
            return Err(format!(
                "caller was reaped, but start receipt failed: {error}"
            ));
        }
        let status = self.child_status.as_ref().unwrap();
        create_json(
            &self.root.join("child-wait.json"),
            &serde_json::json!({"pid":pid,"success":status.success(),"code":status.code(),"actual_wait":true}),
        )?;
        require(
            status.success(),
            "real caller child did not exit successfully; see retained child logs",
        )?;
        let reply: CallerReply = serde_json::from_slice(
            &std::fs::read(self.root.join("caller-reply.json")).map_err(error)?,
        )
        .map_err(error)?;
        require(
            reply.nonce == nonce && reply.account == account() && reply.child_pid == pid,
            "caller reply binding mismatch",
        )?;
        require(
            reply.record.app_id == APP && reply.record.status == ManagedSyncStatus::Pending,
            "caller reply not a pending owned request",
        )?;
        Ok(reply.record)
    }
}

async fn drain(
    runtime: &mut Runtime,
    task: Task<Message>,
    roots: &KnownNativeRoots,
) -> Result<usize, String> {
    let mut queue = VecDeque::from([task]);
    let mut finished = 0;
    let mut failure = None;
    while let Some(task) = queue.pop_front() {
        let Some(mut stream) = iced_runtime::task::into_stream(task) else {
            continue;
        };
        while let Some(action) = stream.next().await {
            match action {
                iced_runtime::Action::Output(message) => {
                    if let Message::Finished(completion) = &message {
                        finished += 1;
                        if let Err(error) = &completion.operation {
                            failure.get_or_insert(error.clone());
                        }
                        if let Err(error) = &completion.snapshot {
                            failure.get_or_insert(error.clone());
                        }
                    }
                    queue.push_back(update(runtime, message, true, roots.clone()));
                }
                _ => {
                    failure.get_or_insert(
                        "managed headless task produced an unexpected UI effect".into(),
                    );
                }
            }
        }
    }
    require(
        is_quiescent(runtime),
        "actual main managed task did not become quiescent",
    )?;
    if let Some(error) = failure {
        Err(error)
    } else {
        Ok(finished)
    }
}
async fn dispatch(
    runtime: &mut Runtime,
    message: Message,
    roots: &KnownNativeRoots,
) -> Result<usize, String> {
    let task = update(runtime, message, true, roots.clone());
    drain(runtime, task, roots).await
}
fn row(runtime: &Runtime) -> Result<Attachment, String> {
    require(
        state(runtime).attachments().len() == 1,
        "expected one owned managed attachment",
    )?;
    Ok(state(runtime).attachments()[0].clone())
}
#[derive(Deserialize)]
struct Entry {
    path: String,
    entry: ManifestEntry,
}
async fn stored_version(
    observer: &Client,
    expected: &[u8],
    expected_count: usize,
) -> Result<String, String> {
    let blocks = observer
        .log_read(&id("entries"), 0, 64)
        .await
        .map_err(error)?;
    require(
        blocks.len() == expected_count,
        "actual entry log did not advance exactly once",
    )?;
    let latest: Entry =
        serde_json::from_slice(blocks.last().ok_or("no actual entry record")?).map_err(error)?;
    require(
        latest.path == "after-exit.txt" && !latest.entry.deleted && latest.entry.chunks == 1,
        "unexpected stored entry shape",
    )?;
    let hash = hex::encode(Sha256::digest(expected));
    require(
        latest.entry.content_hash == hash && latest.entry.size == expected.len() as u64,
        "stored entry digest/size mismatch",
    )?;
    let key = latest
        .entry
        .object_key
        .ok_or("missing actual chunk object key")?;
    let bytes = observer
        .file_get(
            &id("files"),
            &format!(".centeralsync/objects/{key}/00000000"),
        )
        .await
        .map_err(error)?
        .ok_or("stored chunk missing")?;
    require(bytes == expected, "actual backend payload bytes differ")?;
    Ok(hash)
}

async fn exercise(
    fixture: &mut Fixture,
    provider: &ServiceRuntime,
    runtime: &mut Runtime,
    roots: &KnownNativeRoots,
) -> Result<(), String> {
    let request = fixture.caller().await?;
    require(
        fixture.child.is_none() && fixture.child_status.is_some_and(|s| s.success()),
        "caller closure not established",
    )?;
    let endpoint: centeral_sdk::Endpoint =
        serde_json::from_slice(&std::fs::read(fixture.root.join("endpoint.json")).map_err(error)?)
            .map_err(error)?;
    let context = Context {
        account_id: account(),
        generation: 1,
        endpoint,
        config_dir: fixture.root.join("main-config"),
    };
    let task = set_context(runtime, Some((context, provider.managed_sync_controller())));
    drain(runtime, task, roots).await?;
    require(
        state(runtime).requests() == [request.clone()],
        "main owner did not load actual child request",
    )?;
    let folder = fixture.root.join("managed-folder");
    std::fs::create_dir(&folder).map_err(error)?;
    let proof = RootProof::open_existing(&folder).map_err(error)?;
    dispatch(
        runtime,
        Message::Run(Box::new(Action::Approve(LocalReview {
            request: request.clone(),
            root: proof.snapshot().clone(),
            mode: SyncMode::SendReceive,
            caller_relinquished: true,
        }))),
        roots,
    )
    .await?;
    require(
        row(runtime)?.set.is_some() && !row(runtime)?.needs_review,
        "actual approval did not finish initial setup",
    )?;
    let observer = Client::connect_to(APP, fixture.root.join("endpoint.json"))
        .await
        .map_err(error)?;
    let observer = observer.pin_provider_generation().await.map_err(error)?;
    require(
        observer
            .log_read(&id("entries"), 0, 64)
            .await
            .map_err(error)?
            .is_empty(),
        "empty setup unexpectedly published payload",
    )?;
    for (index, bytes) in [
        b"version one written only after caller exit".as_slice(),
        b"version two independently edited after the first completed managed tick".as_slice(),
    ]
    .into_iter()
    .enumerate()
    {
        std::fs::write(folder.join("after-exit.txt"), bytes).map_err(error)?;
        let completed = dispatch(runtime, Message::Tick, roots).await?;
        require(
            completed == 1,
            "Tick did not complete exactly one real managed task",
        )?;
        stored_version(&observer, bytes, index + 1).await?;
        let current = row(runtime)?;
        require(
            current
                .set
                .as_ref()
                .is_some_and(|set| set.last_sync_ms.is_some())
                && !current.needs_review,
            "main snapshot did not retain successful actual sync",
        )?;
        require(
            current
                .last_completed_sync_ms
                .is_some_and(|time| time > 0 && time <= crate::app::unix_millis()),
            "fully closed managed cycle did not retain its completion time",
        )?;
        require(
            fixture.child.is_none(),
            "caller unexpectedly retained a live process",
        )?;
    }
    let current = row(runtime)?;
    let last_completed = current.last_completed_sync_ms;
    dispatch(
        runtime,
        Message::Run(Box::new(Action::Pause(current))),
        roots,
    )
    .await?;
    require(
        !row(runtime)?.enabled && !row(runtime)?.stopped,
        "normal Pause did not complete",
    )?;
    require(
        row(runtime)?.last_completed_sync_ms == last_completed,
        "Pause changed sync completion history",
    )?;
    let current = row(runtime)?;
    dispatch(
        runtime,
        Message::Run(Box::new(Action::Stop(current))),
        roots,
    )
    .await?;
    let current = row(runtime)?;
    require(
        current.stopped && !current.enabled && !current.needs_review,
        "normal Stop did not complete",
    )?;
    require(
        current.last_completed_sync_ms == last_completed,
        "Stop changed sync completion history",
    )?;
    let terminal = observer
        .managed_folder_sync(request.operation_id)
        .await
        .map_err(error)?
        .ok_or("missing terminal caller receipt")?;
    require(
        terminal.status == ManagedSyncStatus::Stopped,
        "Provider terminal status is not Stopped",
    )?;
    require(
        provider
            .managed_sync_controller()
            .recovery_receipt(&terminal)
            .await
            .map_err(|_| "cycle debt query failed")?
            .is_none(),
        "native local-cycle debt remains",
    )?;
    let registry = managed_registry::Registry::open(&fixture.root.join("main-config"))?;
    let data = registry.load()?;
    require(
        data.approvals.is_empty()
            && data.records.len() == 1
            && data
                .records
                .iter()
                .all(|r| r.view.stopped && r.in_flight.is_none() && r.completed_cycle.is_none()),
        "durable main cycle/acknowledgment debt remains",
    )?;
    require(
        data.records[0].view.last_completed_sync_ms == last_completed,
        "Completion history did not survive registry reload",
    )?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn main_managed_sync_continues_after_real_caller_exit() {
    let mut fixture = Fixture::new();
    let endpoint = fixture.root.join("endpoint.json");
    let native = fixture.root.join("native-folder");
    std::fs::create_dir(&native).unwrap();
    let native_saved = fixture.root.join("unrelated-native-config.json");
    let untouched = b"owned unrelated native configuration: keep byte-for-byte\n";
    std::fs::write(&native_saved, untouched).unwrap();
    let provider = service::start_with_identity_at(
        fixture.root.join("provider"),
        None,
        Some(account()),
        &endpoint,
    )
    .await
    .unwrap();
    let roots = KnownNativeRoots::Available(vec![native]);
    let mut runtime = Runtime::default();
    let outcome = AssertUnwindSafe(exercise(&mut fixture, &provider, &mut runtime, &roots))
        .catch_unwind()
        .await;
    // Even a failed assertion attempts ordinary owned Stop after real task drain.
    let mut cleanup_errors = Vec::new();
    if is_quiescent(&runtime) {
        for attachment in state(&runtime).attachments().to_vec() {
            if !attachment.stopped
                && let Err(error) = dispatch(
                    &mut runtime,
                    Message::Run(Box::new(Action::Stop(attachment))),
                    &roots,
                )
                .await
            {
                cleanup_errors.push(error);
            }
        }
    } else {
        cleanup_errors.push("main task completion remains unknown".into());
    }
    let main_closed =
        is_quiescent(&runtime) && shutdown_error(&runtime).is_none() && cleanup_errors.is_empty();
    let task = set_context(&mut runtime, None);
    if let Err(error) = drain(&mut runtime, task, &roots).await {
        cleanup_errors.push(error);
    }
    drop(runtime);
    let closed = tokio::time::timeout(Duration::from_secs(20), provider.clone().shutdown()).await;
    let ipc_finished = provider.is_ipc_finished();
    let endpoint_present = endpoint.exists();
    let child_reaped = fixture.child.is_none() && fixture.child_status.is_some();
    let native_unchanged =
        std::fs::read(&native_saved).ok().as_deref() == Some(untouched.as_slice());
    let clean = main_closed
        && cleanup_errors.is_empty()
        && closed.is_ok()
        && ipc_finished
        && !endpoint_present
        && child_reaped;
    let _ = create_json(
        &fixture.root.join("parent-closure.json"),
        &serde_json::json!({"child_reaped":child_reaped,"main_closed":main_closed,"provider_shutdown_returned":closed.is_ok(),"ipc_finished":ipc_finished,"endpoint_present":endpoint_present,"native_config_unchanged":native_unchanged,"cleanup_errors":cleanup_errors,"retirement_id":provider.retirement_id()}),
    );
    drop(provider);
    if !clean {
        panic!(
            "owned managed fixture closure unconfirmed; retained {}",
            fixture.root.display()
        );
    }
    // Keep original child logs, request/intent and closure receipts for every
    // failure, even when actual owned shutdown itself succeeded.
    if matches!(&outcome, Ok(Ok(()))) && native_unchanged {
        drop(fixture.directory.take());
    } else {
        fixture.preservation_reason = "feature/preservation failure; owned closure confirmed";
    }
    assert!(
        native_unchanged,
        "unrelated owned native configuration changed"
    );
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(error)) => panic!("actual caller-exit managed exercise failed: {error}"),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

#[path = "managed_sync_point_restart_tests.rs"]
mod sync_point_restart;
