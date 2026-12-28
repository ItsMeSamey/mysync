//! Dedicated storage actor. Non-Send Hypercore/Hyperdrive handles stay on one thread.

use centeral_sdk::protocol::{FileEntry, ResourceKind};
use hyperdrive_rs::{Hyperdrive, PutOptions};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};

pub(crate) mod admission;

// Opaque original Provider guards, never a BackendWorker or service reference.
// Mutex supplies Sync for Send guards; it is never locked by storage.
pub(crate) type CompletionOwnership = Arc<std::sync::Mutex<Box<dyn Send>>>;

type Files = Vec<FileEntry>;
type FilePaths = Vec<String>;

const BACKEND_QUEUE_COMMANDS: usize = 64;
const BACKEND_QUEUE_BYTES: usize = 32 * 1024 * 1024;
const BACKEND_BLOCK_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const BACKEND_FILE_RESPONSE_BYTES: usize = 3 * 1024 * 1024;
const BACKEND_FILE_LIST_HASH_BYTES: usize = 32 * 1024 * 1024;
const BACKEND_FILE_PATH_BYTES: usize = 32 * 1024 * 1024;
const MAX_OPEN_BACKENDS: usize = 128;

#[derive(Clone)]
pub struct BackendWorker {
    sender: mpsc::Sender<QueuedCommand>,
    queue_bytes: Arc<Semaphore>,
    stop: watch::Sender<bool>,
    completion: watch::Receiver<Option<Result<(), String>>>,
    admission: Option<Arc<dyn admission::Admission>>,
    completion_ownership: Option<CompletionOwnership>,
}

// This guard must be declared before the private runtime. Its result is published
// only after the actor future/pool and then that runtime have been destroyed,
// including during unwinding. An error therefore describes a retired actor.
struct BackendCompletion {
    sender: watch::Sender<Option<Result<(), String>>>,
    result: Result<(), String>,
    // The original Provider endpoint startup lock must outlive the actual
    // storage actor, including startup failure/cancellation before a runtime
    // owner exists. No authority to bind a second Server.
    endpoint_retention: Option<centeral_sdk::EndpointRetention>,
}

impl Drop for BackendCompletion {
    fn drop(&mut self) {
        // All actual storage/runtime locals have already been destroyed.
        // Retire this actor's ownership before publishing completion, not
        // merely when the last BackendWorker handle happens to be dropped.
        drop(self.endpoint_retention.take());
        self.sender.send_replace(Some(self.result.clone()));
    }
}

async fn backend_stop_requested(stop: &mut watch::Receiver<bool>) {
    loop {
        if *stop.borrow() {
            return;
        }
        if stop.changed().await.is_err() {
            return;
        }
    }
}

async fn prepare_backend_read(
    backends: &mut BackendPool,
    path: &Path,
    kind: ResourceKind,
    stop: &watch::Receiver<bool>,
) -> Result<(), String> {
    if *stop.borrow() || stop.has_changed().is_err() {
        return Err("storage worker stopped".into());
    }
    // Opening/creating a backend can write local state. Finish that operation
    // before making the subsequent read cancellable. Its second ensure is then
    // a cache hit on the same active path, with no opening/cache-switch work.
    ensure_backend(backends, path.to_path_buf(), kind).await?;
    Ok(())
}

async fn backend_read_until_stopped<T>(
    stop: &mut watch::Receiver<bool>,
    reply: &mut oneshot::Sender<BackendReply<T>>,
    read: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::select! {
        biased;
        _ = backend_stop_requested(stop) => Err("storage worker stopped".into()),
        _ = reply.closed() => Err("storage request canceled".into()),
        result = read => result,
    }
}

struct QueuedCommand {
    command: Command,
    byte_permit: OwnedSemaphorePermit,
    ownership: Option<CompletionOwnership>,
}

struct BackendReply<T> {
    result: Result<T, String>,
    _byte_permit: OwnedSemaphorePermit,
}

/// Exact nonblocking queue capacity reserved for one completion-owned append.
/// The command bytes, path and private reply are fixed at reservation. Dropping
/// this before commit releases both permits without a backend effect.
pub(crate) struct PreparedCompletionAppend {
    slot: mpsc::OwnedPermit<QueuedCommand>,
    bytes: OwnedSemaphorePermit,
    command: Command,
    reply: oneshot::Receiver<BackendReply<u64>>,
}

pub(crate) struct PendingCompletionAppend {
    reply: oneshot::Receiver<BackendReply<u64>>,
}

impl PreparedCompletionAppend {
    /// Infallible synchronous queue commitment: caller retains its original
    /// grant through this call and moves the actual resource/State guards
    /// into ownership. A reserved queue slot survives receiver.close() so
    /// an already-admitted command drains during ordinary worker retirement.
    /// Actor failure or a lost reply remains an unknown post-admission result.
    pub(crate) fn commit(self, ownership: CompletionOwnership) -> PendingCompletionAppend {
        let _ = self.slot.send(QueuedCommand {
            command: self.command,
            byte_permit: self.bytes,
            ownership: Some(ownership),
        });
        PendingCompletionAppend { reply: self.reply }
    }
}

impl PendingCompletionAppend {
    pub(crate) async fn wait(self) -> Result<u64, String> {
        self.reply.await.map_err(|_| "storage worker dropped its reply".to_string())?.result
    }
}

fn send_backend_reply<T>(
    reply: oneshot::Sender<BackendReply<T>>,
    result: Result<T, String>,
    byte_permit: OwnedSemaphorePermit,
) {
    let _ = reply.send(BackendReply {
        result,
        _byte_permit: byte_permit,
    });
}

enum Command {
    #[cfg(test)]
    TestPauseWithoutBudget {
        entered: oneshot::Sender<()>,
        resume: oneshot::Receiver<()>,
    },
    #[cfg(test)]
    TestPause {
        entered: oneshot::Sender<()>,
        resume: oneshot::Receiver<()>,
    },
    #[cfg(test)]
    TestPanic {
        entered: oneshot::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
        runtime_work_finished: Arc<std::sync::atomic::AtomicBool>,
    },
    Create {
        path: PathBuf,
        kind: ResourceKind,
        reply: oneshot::Sender<BackendReply<String>>,
    },
    Append {
        path: PathBuf,
        block: Vec<u8>,
        reply: oneshot::Sender<BackendReply<u64>>,
    },
    Blocks {
        path: PathBuf,
        start: u64,
        limit: u32,
        reply: oneshot::Sender<BackendReply<Vec<Vec<u8>>>>,
    },
    File {
        path: PathBuf,
        operation: FileOperation,
        reply: oneshot::Sender<BackendReply<FileResult>>,
    },
    Files {
        path: PathBuf,
        prefix: String,
        max_entries: usize,
        reply: oneshot::Sender<BackendReply<Files>>,
    },
    ValidateFilePaths {
        path: PathBuf,
        max_entries: usize,
        reply: oneshot::Sender<BackendReply<usize>>,
    },
    FilePathsPage {
        path: PathBuf,
        after: Option<String>,
        max_entries: usize,
        reply: oneshot::Sender<BackendReply<FilePaths>>,
    },
    Close {
        path: PathBuf,
        reply: oneshot::Sender<BackendReply<()>>,
    },
}

enum Backend {
    Core(Box<centeral_core::log::CoreLog>),
    Drive(Box<Hyperdrive>),
}

impl Backend {
    async fn clear_inactive_read_cache(&mut self) {
        if let Self::Drive(drive) = self {
            drive.clear_read_cache().await;
        }
    }
}

struct BackendEntry {
    backend: Backend,
    last_used: u64,
}

#[derive(Default)]
struct BackendPool {
    entries: HashMap<PathBuf, BackendEntry>,
    access_clock: u64,
    active_path: Option<PathBuf>,
}

impl BackendPool {
    async fn ensure(&mut self, path: PathBuf, kind: ResourceKind) -> Result<&mut Backend, String> {
        self.access_clock = self.access_clock.saturating_add(1);
        let access_clock = self.access_clock;

        if let Some(existing) = self.entries.get(&path) {
            let compatible = matches!(
                (&existing.backend, kind),
                (
                    Backend::Core(_),
                    ResourceKind::KeyValue | ResourceKind::AppendOnlyLog
                ) | (
                    Backend::Drive(_),
                    ResourceKind::Hyperdrive | ResourceKind::BlobStore
                )
            );
            if !compatible {
                return Err(
                    "resource path is already open with an incompatible storage kind".into(),
                );
            }
        } else {
            if self.entries.len() >= MAX_OPEN_BACKENDS {
                self.evict_least_recently_used();
            }
            let backend = open_backend(&path, kind).await?;
            self.entries.insert(
                path.clone(),
                BackendEntry {
                    backend,
                    last_used: access_clock,
                },
            );
        }

        let switched = self
            .active_path
            .as_ref()
            .is_none_or(|active| active != &path);
        if switched {
            if let Some(previous) = self.active_path.take()
                && let Some(entry) = self.entries.get_mut(&previous)
            {
                entry.backend.clear_inactive_read_cache().await;
            }
            self.active_path = Some(path.clone());
        }

        let entry = self
            .entries
            .get_mut(&path)
            .ok_or_else(|| "storage backend disappeared".to_string())?;
        entry.last_used = access_clock;
        Ok(&mut entry.backend)
    }

    fn close(&mut self, path: &PathBuf) {
        self.entries.remove(path);
        if self.active_path.as_ref() == Some(path) {
            self.active_path = None;
        }
    }

    fn evict_least_recently_used(&mut self) {
        let candidate = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(path, _)| path.clone());
        if let Some(path) = candidate {
            self.entries.remove(&path);
            if self.active_path.as_ref() == Some(&path) {
                self.active_path = None;
            }
        }
    }
}

async fn open_backend(path: &Path, kind: ResourceKind) -> Result<Backend, String> {
    match kind {
        ResourceKind::Hyperdrive | ResourceKind::BlobStore => Ok(Backend::Drive(Box::new(
            Hyperdrive::create(path.join("drive"))
                .await
                .map_err(|error| error.to_string())?,
        ))),
        ResourceKind::KeyValue | ResourceKind::AppendOnlyLog => Ok(Backend::Core(Box::new(
            centeral_core::log::CoreLog::create(path.join("core"))
                .await
                .map_err(|error| error.to_string())?,
        ))),
    }
}

#[derive(Clone)]
pub enum FileOperation {
    Put(String, Arc<Vec<u8>>),
    Get(String),
    // Startup recovery must inspect local data without waiting for absent peers.
    GetLocalForRecovery(String),
    GetRange(String, u64, u32),
    Delete(String),
}

pub enum FileResult {
    Applied,
    Value(Option<Vec<u8>>),
}

impl BackendWorker {
    pub fn start() -> Result<Self, String> {
        Self::start_with_endpoint_retention(None)
    }

    pub(crate) fn start_with_endpoint_retention(
        endpoint_retention: Option<centeral_sdk::EndpointRetention>,
    ) -> Result<Self, String> {
        let (sender, receiver) = mpsc::channel(BACKEND_QUEUE_COMMANDS);
        let queue_bytes = Arc::new(Semaphore::new(BACKEND_QUEUE_BYTES));
        let (stop, stop_rx) = watch::channel(false);
        let (completed, completion) = watch::channel(None);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("centeral-storage".into())
            .spawn(move || {
                let mut completion_guard = BackendCompletion {
                    sender: completed,
                    result: Err("storage worker panicked before completing its queue".into()),
                    endpoint_retention,
                };
                // Explicit locals retire queued ownership before completion_guard
                // publishes, including on panic (closure captures would drop later).
                let mut receiver = receiver;
                let mut stop_rx = stop_rx;
                // Declared before runtime: on panic, original guards outlive runtime
                // destruction, including any already accepted blocking storage work.
                let mut active_ownership: Option<CompletionOwnership> = None;
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let error = format!("build storage runtime: {error}");
                        // Construction failed before an actor runtime existed.
                        // Retire the queue and original endpoint retention
                        // before the synchronous caller sees startup failure.
                        drop(receiver);
                        drop(stop_rx);
                        drop(active_ownership);
                        completion_guard.result = Err(error.clone());
                        drop(completion_guard);
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(()));
                runtime.block_on(async {
                    let mut backends = BackendPool::default();
                    let mut stopping = false;
                    loop {
                        let queued = if stopping {
                            receiver.recv().await
                        } else {
                            tokio::select! {
                                biased;
                                _ = backend_stop_requested(&mut stop_rx) => {
                                    receiver.close();
                                    stopping = true;
                                    continue;
                                }
                                queued = receiver.recv() => queued,
                            }
                        };
                        let Some(queued) = queued else { break };
                        let QueuedCommand {
                            command,
                            byte_permit,
                            ownership,
                        } = queued;
                        // Queue ownership is separate from the command, so it
                        // cannot be nested or lost while unwrapping a command.
                        if let Some(ownership) = ownership {
                            active_ownership = Some(ownership);
                        }
                        match command {
                            #[cfg(test)]
                            Command::TestPauseWithoutBudget { entered, resume } => {
                                // A read reserves the full byte budget; this synthetic
                                // pause must not consume one byte of that real admission.
                                drop(byte_permit);
                                let _ = entered.send(());
                                let _ = resume.await;
                            }
                            #[cfg(test)]
                            Command::TestPause { entered, resume } => {
                                let _ = entered.send(());
                                let _ = resume.await;
                                drop(byte_permit);
                            }
                            #[cfg(test)]
                            Command::TestPanic {
                                entered,
                                release,
                                runtime_work_finished,
                            } => {
                                tokio::task::spawn_blocking(move || {
                                    let _ = entered.send(());
                                    release
                                        .recv_timeout(std::time::Duration::from_secs(5))
                                        .unwrap();
                                    runtime_work_finished
                                        .store(true, std::sync::atomic::Ordering::SeqCst);
                                });
                                panic!("injected actor failure after accepting runtime work");
                            }
                            Command::Create { path, kind, reply } => {
                                let result = ensure_backend(&mut backends, path, kind).await.map(
                                    |backend| match backend {
                                        Backend::Core(core) => hex::encode(core.key()),
                                        Backend::Drive(drive) => hex::encode(drive.key()),
                                    },
                                );
                                send_backend_reply(reply, result, byte_permit);
                            }
                            Command::Append { path, block, reply } => {
                                let result = match ensure_backend(
                                    &mut backends,
                                    path,
                                    ResourceKind::AppendOnlyLog,
                                )
                                .await
                                {
                                    Ok(Backend::Core(core)) => {
                                        core.append(&block).await.map_err(|error| error.to_string())
                                    }
                                    Ok(Backend::Drive(_)) => Err("resource is not a core".into()),
                                    Err(error) => Err(error),
                                };
                                send_backend_reply(reply, result, byte_permit);
                            }
                            Command::Blocks {
                                path,
                                start,
                                limit,
                                mut reply,
                            } => {
                                let result = async {
                                    prepare_backend_read(
                                        &mut backends,
                                        &path,
                                        ResourceKind::AppendOnlyLog,
                                        &stop_rx,
                                    )
                                    .await?;
                                    backend_read_until_stopped(
                                        &mut stop_rx,
                                        &mut reply,
                                        read_blocks(&mut backends, path, start, limit),
                                    )
                                    .await
                                }
                                .await;
                                send_backend_reply(reply, result, byte_permit);
                            }
                            Command::File {
                                path,
                                operation,
                                mut reply,
                            } => {
                                let result = if matches!(
                                    &operation,
                                    FileOperation::Put(..) | FileOperation::Delete(..)
                                ) {
                                    // Accepted mutations run to completion even if their caller
                                    // has gone away or shutdown was requested meanwhile.
                                    file_operation(&mut backends, path, operation).await
                                } else {
                                    async {
                                        prepare_backend_read(
                                            &mut backends,
                                            &path,
                                            ResourceKind::Hyperdrive,
                                            &stop_rx,
                                        )
                                        .await?;
                                        backend_read_until_stopped(
                                            &mut stop_rx,
                                            &mut reply,
                                            file_operation(&mut backends, path, operation),
                                        )
                                        .await
                                    }
                                    .await
                                };
                                send_backend_reply(reply, result, byte_permit);
                            }
                            Command::Files {
                                path,
                                prefix,
                                max_entries,
                                mut reply,
                            } => {
                                let result = async {
                                    prepare_backend_read(
                                        &mut backends,
                                        &path,
                                        ResourceKind::Hyperdrive,
                                        &stop_rx,
                                    )
                                    .await?;
                                    backend_read_until_stopped(
                                        &mut stop_rx,
                                        &mut reply,
                                        list_files(&mut backends, path, &prefix, max_entries),
                                    )
                                    .await
                                }
                                .await;
                                send_backend_reply(reply, result, byte_permit);
                            }
                            Command::ValidateFilePaths {
                                path,
                                max_entries,
                                mut reply,
                            } => {
                                let result = async {
                                    prepare_backend_read(
                                        &mut backends,
                                        &path,
                                        ResourceKind::Hyperdrive,
                                        &stop_rx,
                                    )
                                    .await?;
                                    backend_read_until_stopped(
                                        &mut stop_rx,
                                        &mut reply,
                                        validate_file_paths(&mut backends, path, max_entries),
                                    )
                                    .await
                                }
                                .await;
                                send_backend_reply(reply, result, byte_permit);
                            }
                            Command::FilePathsPage {
                                path,
                                after,
                                max_entries,
                                mut reply,
                            } => {
                                let result = async {
                                    prepare_backend_read(
                                        &mut backends,
                                        &path,
                                        ResourceKind::Hyperdrive,
                                        &stop_rx,
                                    )
                                    .await?;
                                    backend_read_until_stopped(
                                        &mut stop_rx,
                                        &mut reply,
                                        list_file_paths_page(
                                            &mut backends,
                                            path,
                                            after.as_deref(),
                                            max_entries,
                                        ),
                                    )
                                    .await
                                }
                                .await;
                                send_backend_reply(reply, result, byte_permit);
                            }
                            Command::Close { path, reply } => {
                                backends.close(&path);
                                send_backend_reply(reply, Ok(()), byte_permit);
                            }
                        }
                        // Reply send is synchronous; original guards are held through storage.
                        drop(active_ownership.take());
                    }
                });
                drop(runtime);
                drop(receiver);
                completion_guard.result = Ok(());
            })
            .map_err(|error| format!("start storage worker: {error}"))?;
        ready_rx
            .recv()
            .map_err(|_| "storage worker stopped during startup".to_string())??;
        Ok(Self {
            sender,
            queue_bytes,
            stop,
            completion,
            admission: None,
            completion_ownership: None,
        })
    }

    #[cfg(all(test, feature = "tui"))]
    pub(crate) async fn pause_accepted_files_for_tui_test(
        &self,
        path: PathBuf,
    ) -> (
        oneshot::Sender<()>,
        watch::Receiver<bool>,
        watch::Receiver<Option<Result<(), String>>>,
    ) {
        self.file(
            path.clone(),
            FileOperation::Put("remove".into(), Arc::new(b"old".to_vec())),
        )
        .await
        .expect("seed accepted-mutation fixture");
        let resume = tests::pause_actor(self).await;
        for operation in [
            FileOperation::Put("keep".into(), Arc::new(b"accepted".to_vec())),
            FileOperation::Delete("remove".into()),
        ] {
            let (reply, abandoned) = oneshot::channel();
            tests::enqueue(
                self,
                Command::File {
                    path: path.clone(),
                    operation,
                    reply,
                },
            )
            .await;
            drop(abandoned);
        }
        (resume, self.stop.subscribe(), self.completion.clone())
    }

    /// Stop accepting work without blocking a destructor or caller thread.
    pub fn request_shutdown(&self) {
        self.queue_bytes.close();
        self.stop.send_replace(true);
    }

    /// Retire this actor, including all accepted mutations and cached handles.
    /// Canceling this wait does not cancel retirement; any clone can resume it.
    /// A published result follows private runtime destruction. A missing
    /// completion receipt is an error and never confirms successful retirement.
    pub async fn shutdown(&self) -> Result<(), String> {
        self.request_shutdown();
        let mut completion = self.completion.clone();
        loop {
            if let Some(result) = completion.borrow().clone() {
                return result;
            }
            completion
                .changed()
                .await
                .map_err(|_| "storage retirement completion receipt is unavailable".to_owned())?;
        }
    }

    pub async fn create(&self, path: PathBuf, kind: ResourceKind) -> Result<String, String> {
        self.call(1, |reply| Command::Create { path, kind, reply })
            .await
    }

    pub async fn append(&self, path: PathBuf, block: Vec<u8>) -> Result<u64, String> {
        let weight = block.len();
        self.call(weight, |reply| Command::Append { path, block, reply })
            .await
    }

    /// Private Provider seam for a typed exact commit, after materializing its
    /// prior value and before persisting any durable reservation. Do not wait
    /// here: full-budget reads and other queued operations must not deadlock
    /// against the caller's original State/lifecycle lock. Either both exact
    /// permits are reserved or no append can be admitted.
    pub(crate) fn try_prepare_completion_append(
        &self, path: PathBuf, block: Vec<u8>,
    ) -> Result<PreparedCompletionAppend, String> {
        if self.admission.is_some() || self.completion_ownership.is_some() {
            return Err("prepared append requires the original storage worker".into());
        }
        if *self.stop.borrow() {
            return Err("storage worker stopped".into());
        }
        if block.is_empty() || block.len() > BACKEND_QUEUE_BYTES {
            return Err("storage command exceeds queue byte budget".into());
        }
        let bytes = self.queue_bytes.clone().try_acquire_many_owned(block.len() as u32)
            .map_err(|_| "storage append capacity unavailable".to_string())?;
        let slot = self.sender.clone().try_reserve_owned()
            .map_err(|_| "storage append capacity unavailable".to_string())?;
        let (reply, receive) = oneshot::channel();
        Ok(PreparedCompletionAppend {
            slot, bytes, command: Command::Append { path, block, reply },
            reply: receive,
        })
    }

    /// Retain original Provider guards in every accepted command, independently
    /// of request-task cancellation. Only the typed Provider seam uses this clone.
    pub(crate) fn with_completion_ownership(&self, ownership: CompletionOwnership) -> Self {
        let mut worker = self.clone();
        worker.completion_ownership = Some(ownership);
        worker
    }

    #[cfg(test)]
    pub(crate) async fn pause_for_conditional_kv_test(&self) -> oneshot::Sender<()> {
        let (entered, observed) = oneshot::channel();
        let (resume, resumed) = oneshot::channel();
        tests::enqueue(
            self,
            Command::TestPauseWithoutBudget {
                entered,
                resume: resumed,
            },
        )
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(5), observed)
            .await
            .unwrap()
            .unwrap();
        resume
    }

    // Enqueue an owned synthetic pause after a real compare-read, before
    // the typed append reserves capacity. Do not consume read byte budget
    // while the actor is paused. Production has no such entry point.
    #[cfg(test)]
    pub(crate) fn pause_before_completion_append_for_test(&self)
        -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let byte_permit = self.queue_bytes.clone().try_acquire_many_owned(1).unwrap();
        let slot = self.sender.clone().try_reserve_owned().unwrap();
        let (entered, observed) = oneshot::channel();
        let (resume, resumed) = oneshot::channel();
        let _ = slot.send(QueuedCommand {
            command: Command::TestPauseWithoutBudget { entered, resume: resumed },
            byte_permit,
            ownership: None,
        });
        (observed, resume)
    }

    #[cfg(test)]
    pub(crate) fn queued_for_conditional_kv_test(&self) -> usize {
        BACKEND_QUEUE_COMMANDS - self.sender.capacity()
    }

    pub async fn blocks(
        &self,
        path: PathBuf,
        start: u64,
        limit: u32,
    ) -> Result<Vec<Vec<u8>>, String> {
        self.call(BACKEND_BLOCK_RESPONSE_BYTES, |reply| Command::Blocks {
            path,
            start,
            limit,
            reply,
        })
        .await
    }

    pub async fn file(
        &self,
        path: PathBuf,
        operation: FileOperation,
    ) -> Result<FileResult, String> {
        let weight = match &operation {
            FileOperation::Put(_, bytes) => bytes.len(),
            FileOperation::Get(_) | FileOperation::GetLocalForRecovery(_) => {
                BACKEND_FILE_RESPONSE_BYTES
            }
            FileOperation::GetRange(_, offset, length) => {
                if *length > centeral_sdk::protocol::MAX_FILE_GET_RANGE_BYTES
                    || offset.checked_add(u64::from(*length)).is_none()
                {
                    return Err("invalid file read range".into());
                }
                *length as usize + std::mem::size_of::<Vec<u8>>()
            }
            FileOperation::Delete(_) => 1,
        };
        self.call(weight, |reply| Command::File {
            path,
            operation,
            reply,
        })
        .await
    }

    pub async fn files(
        &self,
        path: PathBuf,
        prefix: String,
        max_entries: usize,
    ) -> Result<Files, String> {
        self.call(BACKEND_QUEUE_BYTES, |reply| Command::Files {
            path,
            prefix,
            max_entries,
            reply,
        })
        .await
    }

    pub async fn validate_file_paths(
        &self,
        path: PathBuf,
        max_entries: usize,
    ) -> Result<usize, String> {
        self.call(1, |reply| Command::ValidateFilePaths {
            path,
            max_entries,
            reply,
        })
        .await
    }

    pub async fn file_paths_page(
        &self,
        path: PathBuf,
        after: Option<String>,
        max_entries: usize,
    ) -> Result<FilePaths, String> {
        self.call(BACKEND_FILE_PATH_BYTES, |reply| Command::FilePathsPage {
            path,
            after,
            max_entries,
            reply,
        })
        .await
    }

    pub async fn close(&self, path: PathBuf) -> Result<(), String> {
        self.call(1, |reply| Command::Close { path, reply }).await
    }

    async fn call<T>(
        &self,
        queued_bytes: usize,
        command: impl FnOnce(oneshot::Sender<BackendReply<T>>) -> Command,
    ) -> Result<T, String> {
        let permits = u32::try_from(queued_bytes.max(1))
            .map_err(|_| "storage command exceeds queue byte budget".to_string())?;
        if permits as usize > BACKEND_QUEUE_BYTES {
            return Err("storage command exceeds queue byte budget".into());
        }
        let mut stop = self.stop.subscribe();
        if *stop.borrow() {
            return Err("storage worker stopped".into());
        }
        let byte_permit = self
            .queue_bytes
            .clone()
            .acquire_many_owned(permits)
            .await
            .map_err(|_| "storage worker stopped".to_string())?;
        let (reply, receive) = oneshot::channel();
        let command = command(reply);
        let queued = QueuedCommand {
            command,
            byte_permit,
            ownership: self.completion_ownership.clone(),
        };
        if let Some(admission) = &self.admission {
            self.send_with_admission(queued, admission.as_ref(), &mut stop)
                .await?;
        } else {
            tokio::select! {
                biased;
                _ = backend_stop_requested(&mut stop) => return Err("storage worker stopped".into()),
                result = self.sender.send(queued) => result.map_err(|_| "storage worker stopped".to_string())?,
            }
        }
        let reply = receive
            .await
            .map_err(|_| "storage worker dropped its reply".to_string())?;
        reply.result
    }
}

async fn ensure_backend(
    backends: &mut BackendPool,
    path: PathBuf,
    kind: ResourceKind,
) -> Result<&mut Backend, String> {
    backends.ensure(path, kind).await
}

async fn read_blocks(
    backends: &mut BackendPool,
    path: PathBuf,
    start: u64,
    limit: u32,
) -> Result<Vec<Vec<u8>>, String> {
    let Backend::Core(core) = ensure_backend(backends, path, ResourceKind::AppendOnlyLog).await?
    else {
        return Err("resource is not a core".into());
    };
    let core_len = core.len();
    if start >= core_len {
        return Ok(Vec::new());
    }
    let requested_end = start
        .checked_add(u64::from(limit.min(10_000)))
        .unwrap_or(core_len);
    let end = core_len.min(requested_end);
    let capacity = usize::try_from(end - start)
        .map_err(|_| "block read range exceeds platform usize".to_string())?;
    let mut blocks = Vec::with_capacity(capacity.min(256));
    let mut bytes = 0usize;
    for index in start..end {
        let block = core
            .get(index)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| {
                format!("core block {index} is missing below advertised length {core_len}")
            })?;
        if block.len() > BACKEND_BLOCK_RESPONSE_BYTES {
            return Err(format!(
                "core block {index} exceeds backend response budget of {BACKEND_BLOCK_RESPONSE_BYTES} bytes"
            ));
        }
        if bytes.saturating_add(block.len()) > BACKEND_BLOCK_RESPONSE_BYTES {
            break;
        }
        bytes += block.len();
        blocks.push(block);
    }
    Ok(blocks)
}

async fn file_operation(
    backends: &mut BackendPool,
    path: PathBuf,
    operation: FileOperation,
) -> Result<FileResult, String> {
    let Backend::Drive(drive) = ensure_backend(backends, path, ResourceKind::Hyperdrive).await?
    else {
        return Err("resource is not a drive".into());
    };
    match operation {
        FileOperation::Put(name, bytes) => drive
            .with_metadata_read_options(hyperdrive_rs::ReadOptions {
                wait: false,
                timeout_ms: 0,
            })
            .await
            .map_err(|error| error.to_string())?
            .put(&name, bytes.as_slice(), PutOptions::default())
            .await
            .map(|_| FileResult::Applied)
            .map_err(|error| error.to_string()),
        FileOperation::Get(name) => drive
            .get_limited(&name, BACKEND_FILE_RESPONSE_BYTES)
            .await
            .map(FileResult::Value)
            .map_err(|error| error.to_string()),
        FileOperation::GetLocalForRecovery(name) => drive
            .get_limited_with_options(
                &name,
                BACKEND_FILE_RESPONSE_BYTES,
                hyperdrive_rs::ReadOptions {
                    wait: false,
                    timeout_ms: 0,
                },
            )
            .await
            .map(FileResult::Value)
            .map_err(|error| error.to_string()),
        FileOperation::GetRange(name, offset, length) => {
            let Some(entry) = drive
                .entry(&name, false)
                .await
                .map_err(|error| error.to_string())?
            else {
                return Ok(FileResult::Value(None));
            };
            let Some(blob) = entry.value.blob else {
                return Ok(FileResult::Value(None));
            };
            let bytes = drive
                .get_blobs()
                .read_at(&blob, offset, length)
                .await
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "file range starts past the end of the file".to_string())?;
            Ok(FileResult::Value(Some(bytes)))
        }
        FileOperation::Delete(name) => drive
            .with_metadata_read_options(hyperdrive_rs::ReadOptions {
                wait: false,
                timeout_ms: 0,
            })
            .await
            .map_err(|error| error.to_string())?
            .delete(&name)
            .await
            .map(|_| FileResult::Applied)
            .map_err(|error| error.to_string()),
    }
}

async fn validate_file_paths(
    backends: &mut BackendPool,
    path: PathBuf,
    max_entries: usize,
) -> Result<usize, String> {
    let Backend::Drive(drive) = ensure_backend(backends, path, ResourceKind::Hyperdrive).await?
    else {
        return Err("resource is not a drive".into());
    };
    match drive
        .validate_paths_recursive_limits("/", max_entries, BACKEND_FILE_PATH_BYTES)
        .await
    {
        Ok(count) => Ok(count),
        Err(error) if error.to_string().contains("tree has no root") => Ok(0),
        Err(error) => Err(error.to_string()),
    }
}

async fn list_file_paths_page(
    backends: &mut BackendPool,
    path: PathBuf,
    after: Option<&str>,
    max_entries: usize,
) -> Result<FilePaths, String> {
    let Backend::Drive(drive) = ensure_backend(backends, path, ResourceKind::Hyperdrive).await?
    else {
        return Err("resource is not a drive".into());
    };
    match drive
        .paths_recursive_page_limited_bytes("/", after, max_entries, BACKEND_FILE_PATH_BYTES)
        .await
    {
        Ok(paths) => Ok(paths),
        Err(error) if error.to_string().contains("tree has no root") => Ok(Vec::new()),
        Err(error) => Err(error.to_string()),
    }
}

async fn list_files(
    backends: &mut BackendPool,
    path: PathBuf,
    prefix: &str,
    max_entries: usize,
) -> Result<Files, String> {
    let Backend::Drive(drive) = ensure_backend(backends, path, ResourceKind::Hyperdrive).await?
    else {
        return Err("resource is not a drive".into());
    };
    let entries = match drive
        .paths_prefix_limited_bytes("/", prefix, max_entries, BACKEND_FILE_PATH_BYTES)
        .await
    {
        Ok(entries) => entries,
        // A newly created Hyperdrive has a header but its `files` sub-tree has
        // no root until the first write. Its observable directory is empty.
        Err(error) if error.to_string().contains("tree has no root") => Vec::new(),
        Err(error) => return Err(error.to_string()),
    };
    let mut files = Vec::new();
    let mut hashed_bytes = 0usize;
    for path in entries {
        if files.len() >= max_entries {
            return Err(format!("file list exceeds {max_entries} entries"));
        }
        if let Some((hash, size)) = drive
            .fold_limited(
                &path,
                BACKEND_FILE_RESPONSE_BYTES,
                (Sha256::new(), 0usize),
                |(hash, size), bytes| {
                    *size = size.saturating_add(bytes.len());
                    // Keep reading after the budget is crossed so a later read
                    // error retains precedence. The rejected digest is unused.
                    if hashed_bytes.saturating_add(*size) <= BACKEND_FILE_LIST_HASH_BYTES {
                        hash.update(bytes);
                    }
                },
            )
            .await
            .map_err(|error| error.to_string())?
        {
            // Finish the file read before checking the cumulative budget, so
            // its read errors keep their precedence over the listing limit.
            if hashed_bytes.saturating_add(size) > BACKEND_FILE_LIST_HASH_BYTES {
                return Err(format!(
                    "file list hashing exceeds {BACKEND_FILE_LIST_HASH_BYTES} bytes"
                ));
            }
            hashed_bytes = hashed_bytes.saturating_add(size);
            files.push(FileEntry {
                path,
                size: size as u64,
                content_hash: hex::encode(hash.finalize()),
            });
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn startup_endpoint_lock_is_held_by_real_storage_actor_until_retired() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint = temp.path().join("endpoint.json");
        let reservation = centeral_sdk::EndpointReservation::reserve(&endpoint).await.unwrap();
        let worker = BackendWorker::start_with_endpoint_retention(Some(reservation.retain())).unwrap();
        // Simulate aborted Provider initialization before IPC publish. Keep
        // the real original actor, not a fake socket or a held UI reference.
        drop(reservation);
        assert!(!endpoint.exists());
        assert!(matches!(
            centeral_sdk::EndpointReservation::reserve(&endpoint).await,
            Err(centeral_sdk::Error::AlreadyRunning)
        ));
        let still_live_handle = worker.clone();
        worker.shutdown().await.unwrap();
        // The actor completion, rather than arbitrary handle drop order,
        // releases its independent startup ownership.
        let replacement = centeral_sdk::EndpointReservation::reserve(&endpoint).await.unwrap();
        drop(replacement);
        drop(still_live_handle);
    }

    use super::*;

    pub(super) async fn enqueue(worker: &BackendWorker, command: Command) {
        enqueue_with_ownership(worker, command, None).await;
    }

    async fn enqueue_with_ownership(
        worker: &BackendWorker,
        command: Command,
        ownership: Option<CompletionOwnership>,
    ) {
        let byte_permit = worker.queue_bytes.clone().acquire_owned().await.unwrap();
        worker
            .sender
            .send(QueuedCommand {
                command,
                byte_permit,
                ownership,
            })
            .await
            .unwrap();
    }

    pub(super) async fn pause_actor(worker: &BackendWorker) -> oneshot::Sender<()> {
        let (entered, observed) = oneshot::channel();
        let (resume, resumed) = oneshot::channel();
        enqueue(
            worker,
            Command::TestPause {
                entered,
                resume: resumed,
            },
        )
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(5), observed)
            .await
            .unwrap()
            .unwrap();
        resume
    }

    #[tokio::test]
    async fn shutdown_drains_abandoned_mutations_and_releases_cached_backends() {
        let temp = tempfile::tempdir().unwrap();
        let core_path = temp.path().join("core-resource");
        let drive_path = temp.path().join("drive-resource");
        let worker = BackendWorker::start().unwrap();
        let retained = worker.clone();
        let key = worker
            .create(core_path.clone(), ResourceKind::AppendOnlyLog)
            .await
            .unwrap();
        worker
            .append(core_path.clone(), b"before".to_vec())
            .await
            .unwrap();
        worker
            .file(
                drive_path.clone(),
                FileOperation::Put("remove".into(), Arc::new(b"old".to_vec())),
            )
            .await
            .unwrap();
        let resume = pause_actor(&worker).await;
        let (reply, abandoned) = oneshot::channel();
        enqueue(
            &worker,
            Command::Append {
                path: core_path.clone(),
                block: b"accepted".to_vec(),
                reply,
            },
        )
        .await;
        drop(abandoned);
        let (reply, abandoned) = oneshot::channel();
        enqueue(
            &worker,
            Command::File {
                path: drive_path.clone(),
                operation: FileOperation::Put("keep".into(), Arc::new(b"new".to_vec())),
                reply,
            },
        )
        .await;
        drop(abandoned);
        let (reply, abandoned) = oneshot::channel();
        enqueue(
            &worker,
            Command::File {
                path: drive_path.clone(),
                operation: FileOperation::Delete("remove".into()),
                reply,
            },
        )
        .await;
        drop(abandoned);
        // Exercise both callers that were already waiting when admission closes.
        for _ in 3..BACKEND_QUEUE_COMMANDS {
            let (reply, abandoned) = oneshot::channel();
            enqueue(
                &worker,
                Command::Close {
                    path: temp.path().join("unopened"),
                    reply,
                },
            )
            .await;
            drop(abandoned);
        }
        let mut queue_waiter =
            Box::pin(worker.append(core_path.clone(), b"queue rejected".to_vec()));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut queue_waiter)
                .await
                .is_err()
        );
        let remaining = worker.queue_bytes.available_permits() as u32;
        let held_budget = worker
            .queue_bytes
            .clone()
            .acquire_many_owned(remaining)
            .await
            .unwrap();
        let mut budget_waiter =
            Box::pin(worker.append(core_path.clone(), b"budget rejected".to_vec()));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut budget_waiter)
                .await
                .is_err()
        );
        worker.request_shutdown();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), queue_waiter)
                .await
                .unwrap()
                .is_err()
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), budget_waiter)
                .await
                .unwrap()
                .is_err()
        );
        drop(held_budget);
        assert!(
            retained
                .append(core_path.clone(), b"rejected".to_vec())
                .await
                .is_err()
        );
        resume.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), worker.shutdown())
            .await
            .unwrap()
            .unwrap();
        retained.shutdown().await.unwrap();
        // The old handles remain alive here; retirement must release their pool.
        let reopened = BackendWorker::start().unwrap();
        assert_eq!(
            reopened
                .create(core_path.clone(), ResourceKind::AppendOnlyLog)
                .await
                .unwrap(),
            key
        );
        assert_eq!(
            reopened.blocks(core_path, 0, 10).await.unwrap(),
            vec![b"before".to_vec(), b"accepted".to_vec()]
        );
        assert!(
            matches!(reopened.file(drive_path.clone(), FileOperation::Get("keep".into())).await.unwrap(), FileResult::Value(Some(bytes)) if bytes == b"new")
        );
        assert!(matches!(
            reopened
                .file(drive_path, FileOperation::Get("remove".into()))
                .await
                .unwrap(),
            FileResult::Value(None)
        ));
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn canceled_shutdown_wait_resumes_without_losing_an_accepted_write() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("resource");
        let worker = BackendWorker::start().unwrap();
        worker
            .create(path.clone(), ResourceKind::AppendOnlyLog)
            .await
            .unwrap();
        let resume = pause_actor(&worker).await;
        let (reply, abandoned) = oneshot::channel();
        enqueue(
            &worker,
            Command::Append {
                path: path.clone(),
                block: b"survives canceled wait".to_vec(),
                reply,
            },
        )
        .await;
        drop(abandoned);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), worker.shutdown())
                .await
                .is_err()
        );
        assert!(*worker.stop.borrow());
        assert!(worker.completion.borrow().is_none());
        resume.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), worker.clone().shutdown())
            .await
            .unwrap()
            .unwrap();
        let mut reopened = centeral_core::log::CoreLog::create(path.join("core"))
            .await
            .unwrap();
        assert_eq!(
            reopened.get(0).await.unwrap(),
            Some(b"survives canceled wait".to_vec())
        );
        assert_eq!(reopened.len(), 1);
    }

    #[tokio::test]
    async fn actor_failure_is_reported_only_after_runtime_work_and_pool_retire() {
        use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
        // Record ordering inside Drop, so a fast thread cannot hide a completion
        // published just before queued guards are released.
        struct OwnershipProbe {
            observation: Arc<AtomicU8>,
            finished: Arc<AtomicBool>,
            completion: watch::Receiver<Option<Result<(), String>>>,
        }
        impl Drop for OwnershipProbe {
            fn drop(&mut self) {
                let unpublished = u8::from(self.completion.borrow().is_none()) << 1;
                let runtime_finished = u8::from(self.finished.load(Ordering::SeqCst)) << 2;
                self.observation
                    .store(1 | unpublished | runtime_finished, Ordering::SeqCst);
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("resource");
        let worker = BackendWorker::start().unwrap();
        let retained = worker.clone();
        let key = worker
            .create(path.clone(), ResourceKind::AppendOnlyLog)
            .await
            .unwrap();
        worker
            .append(path.clone(), b"retained".to_vec())
            .await
            .unwrap();
        let (entered, observed) = oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let finished = Arc::new(AtomicBool::new(false));
        let active_dropped = Arc::new(AtomicU8::new(0));
        let queued_dropped = Arc::new(AtomicU8::new(0));
        let ownership = |observation: Arc<AtomicU8>| -> CompletionOwnership {
            let probe: Box<dyn Send> = Box::new(OwnershipProbe {
                observation,
                finished: finished.clone(),
                completion: worker.completion.clone(),
            });
            Arc::new(std::sync::Mutex::new(probe))
        };
        // Commit both owners before allowing the existing actual panic path to run.
        let resume = pause_actor(&worker).await;
        enqueue_with_ownership(
            &worker,
            Command::TestPanic {
                entered,
                release: released,
                runtime_work_finished: finished.clone(),
            },
            Some(ownership(active_dropped.clone())),
        )
        .await;
        let (reply, abandoned) = oneshot::channel();
        enqueue_with_ownership(
            &worker,
            Command::Append {
                path: path.clone(),
                block: b"must not execute after actor panic".to_vec(),
                reply,
            },
            Some(ownership(queued_dropped.clone())),
        )
        .await;
        drop(abandoned);
        assert_eq!(worker.sender.capacity(), BACKEND_QUEUE_COMMANDS - 2);
        resume.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), observed)
            .await
            .unwrap()
            .unwrap();
        // A panic must not publish failure while runtime-owned blocking work is live.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), worker.shutdown())
                .await
                .is_err()
        );
        assert!(!finished.load(Ordering::SeqCst));
        assert_eq!(
            active_dropped.load(Ordering::SeqCst),
            0,
            "active owner remains through runtime work"
        );
        assert_eq!(
            queued_dropped.load(Ordering::SeqCst),
            0,
            "accepted queued owner remains unpublished"
        );
        release.send(()).unwrap();
        let failure = tokio::time::timeout(std::time::Duration::from_secs(5), worker.shutdown())
            .await
            .unwrap()
            .unwrap_err();
        assert!(failure.contains("panicked"));
        assert!(finished.load(Ordering::SeqCst));
        // 1=dropped, 2=completion still unpublished at Drop, 4=runtime work done.
        // The pre-fix captured receiver yields 5 for its queued owner, even if
        // shutdown's waiter happens to be scheduled only after that late drop.
        assert_eq!(
            active_dropped.load(Ordering::SeqCst),
            7,
            "active guards retired before failure publication"
        );
        assert_eq!(
            queued_dropped.load(Ordering::SeqCst),
            7,
            "queued guards retired before failure publication"
        );
        assert_eq!(retained.shutdown().await.unwrap_err(), failure);
        let mut reopened = centeral_core::log::CoreLog::create(path.join("core"))
            .await
            .unwrap();
        assert_eq!(hex::encode(reopened.key()), key);
        assert_eq!(reopened.get(0).await.unwrap(), Some(b"retained".to_vec()));
        reopened.append(b"new owner").await.unwrap();
        assert!(retained.append(path, b"old owner".to_vec()).await.is_err());
        assert_eq!(reopened.len(), 2);
    }

    #[tokio::test]
    async fn shutdown_interrupts_missing_content_read_and_drains_queued_write() {
        let temp = tempfile::tempdir().unwrap();
        let drive_path = temp.path().join("drive-resource");
        let core_path = temp.path().join("core-resource");
        let drive = Hyperdrive::create(drive_path.join("drive")).await.unwrap();
        let entry = drive
            .put("present", b"missing content", PutOptions::default())
            .await
            .unwrap();
        let blob = entry.value.blob.unwrap();
        drive
            .content_core()
            .clear(blob.block_offset, blob.block_offset + blob.block_length)
            .await
            .unwrap();
        drive.close().await.unwrap();
        drop(drive);
        let worker = BackendWorker::start().unwrap();
        worker
            .create(core_path.clone(), ResourceKind::AppendOnlyLog)
            .await
            .unwrap();
        worker
            .create(drive_path.clone(), ResourceKind::Hyperdrive)
            .await
            .unwrap();
        let (reply, mut read) = oneshot::channel();
        enqueue(
            &worker,
            Command::File {
                path: drive_path,
                operation: FileOperation::Get("present".into()),
                reply,
            },
        )
        .await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut read)
                .await
                .is_err(),
            "ordinary read must still wait for missing content"
        );
        let (reply, abandoned) = oneshot::channel();
        enqueue(
            &worker,
            Command::Append {
                path: core_path.clone(),
                block: b"drained after read".to_vec(),
                reply,
            },
        )
        .await;
        drop(abandoned);
        tokio::time::timeout(std::time::Duration::from_secs(5), worker.shutdown())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(read.await.unwrap().result, Err(error) if error.contains("stopped")));
        let mut reopened = centeral_core::log::CoreLog::create(core_path.join("core"))
            .await
            .unwrap();
        assert_eq!(
            reopened.get(0).await.unwrap(),
            Some(b"drained after read".to_vec())
        );
    }

    #[tokio::test]
    async fn abandoned_missing_content_read_releases_actor_before_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let drive_path = temp.path().join("drive-resource");
        let core_path = temp.path().join("core-resource");
        let drive = Hyperdrive::create(drive_path.join("drive")).await.unwrap();
        let entry = drive
            .put("present", b"missing content", PutOptions::default())
            .await
            .unwrap();
        let blob = entry.value.blob.unwrap();
        drive
            .content_core()
            .clear(blob.block_offset, blob.block_offset + blob.block_length)
            .await
            .unwrap();
        drive.close().await.unwrap();
        drop(drive);

        let worker = BackendWorker::start().unwrap();
        let observation = async {
            worker
                .create(core_path.clone(), ResourceKind::AppendOnlyLog)
                .await?;
            worker
                .create(drive_path.clone(), ResourceKind::Hyperdrive)
                .await?;
            let queue = |command| {
                let worker = &worker;
                async move {
                    let byte_permit = worker
                        .queue_bytes
                        .clone()
                        .acquire_owned()
                        .await
                        .map_err(|error| error.to_string())?;
                    worker
                        .sender
                        .send(QueuedCommand {
                            command,
                            byte_permit,
                            ownership: None,
                        })
                        .await
                        .map_err(|error| error.to_string())
                }
            };
            let (reply, mut read) = oneshot::channel();
            queue(Command::File {
                path: drive_path.clone(),
                operation: FileOperation::Get("present".into()),
                reply,
            })
            .await?;
            let read_was_pending =
                tokio::time::timeout(std::time::Duration::from_millis(20), &mut read)
                    .await
                    .is_err();

            // Reuse the active drive before switching to the unrelated core.
            let (reply, put) = oneshot::channel();
            queue(Command::File {
                path: drive_path.clone(),
                operation: FileOperation::Put("available".into(), Arc::new(b"same drive".to_vec())),
                reply,
            })
            .await?;
            let (reply, cached_read) = oneshot::channel();
            queue(Command::File {
                path: drive_path.clone(),
                operation: FileOperation::Get("available".into()),
                reply,
            })
            .await?;
            let (reply, append) = oneshot::channel();
            queue(Command::Append {
                path: core_path.clone(),
                block: b"after canceled read".to_vec(),
                reply,
            })
            .await?;
            drop(read);
            let operations_before_shutdown =
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    (put.await, cached_read.await, append.await)
                })
                .await;
            Ok::<_, String>((read_was_pending, operations_before_shutdown))
        }
        .await;

        // Cleanup is unconditional, including the expected failing baseline.
        tokio::time::timeout(std::time::Duration::from_secs(5), worker.shutdown())
            .await
            .unwrap()
            .unwrap();
        let (read_was_pending, operations_before_shutdown) = observation.unwrap();
        let drive = Hyperdrive::create(drive_path.join("drive")).await.unwrap();
        let stored_file =
            tokio::time::timeout(std::time::Duration::from_secs(5), drive.get("available")).await;
        drive.close().await.unwrap();
        drop(drive);
        let mut core = centeral_core::log::CoreLog::create(core_path.join("core"))
            .await
            .unwrap();
        let stored_block =
            tokio::time::timeout(std::time::Duration::from_secs(5), core.get(0)).await;

        assert!(
            read_was_pending,
            "ordinary read must wait for missing content"
        );
        assert_eq!(stored_file.unwrap().unwrap(), Some(b"same drive".to_vec()));
        assert_eq!(
            stored_block.unwrap().unwrap(),
            Some(b"after canceled read".to_vec())
        );
        assert!(
            matches!(operations_before_shutdown, Ok((Ok(put), Ok(read), Ok(append)))
                if put.result.is_ok()
                    && matches!(&read.result, Ok(FileResult::Value(Some(bytes))) if bytes.as_slice() == b"same drive")
                    && append.result.is_ok()),
            "abandoned read must release the actor before global shutdown"
        );
    }

    #[tokio::test]
    async fn metadata_mutations_fail_without_waiting_or_replacing_sparse_metadata() {
        let (mut pool, path) = memory_drive_pool().await;
        let Backend::Drive(drive) = pool
            .ensure(path.clone(), ResourceKind::Hyperdrive)
            .await
            .unwrap()
        else {
            panic!("expected drive");
        };
        drive
            .put("existing", b"retained bytes", PutOptions::default())
            .await
            .unwrap();
        let metadata = drive.metadata_core().clone();
        let content = drive.content_core().clone();
        let metadata_length = metadata.length().await.unwrap();
        let content_length = content.length().await.unwrap();
        metadata
            .clear(metadata_length - 1, metadata_length)
            .await
            .unwrap();
        drive.clear_read_cache().await;
        assert!(!metadata.has(metadata_length - 1).await.unwrap());
        let put = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            file_operation(
                &mut pool,
                path.clone(),
                FileOperation::Put("new".into(), Arc::new(b"orphan blob".to_vec())),
            ),
        )
        .await
        .expect("missing metadata must return an operation error");
        assert!(put.is_err());
        assert_eq!(metadata.length().await.unwrap(), metadata_length);
        assert!(!metadata.has(metadata_length - 1).await.unwrap());
        let after_put_content = content.length().await.unwrap();
        assert!(
            after_put_content > content_length,
            "preserve Hyperdrive's blob-before-metadata ordering"
        );
        let delete = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            file_operation(
                &mut pool,
                path.clone(),
                FileOperation::Delete("existing".into()),
            ),
        )
        .await
        .expect("missing metadata delete must return an operation error");
        assert!(delete.is_err());
        assert_eq!(metadata.length().await.unwrap(), metadata_length);
        assert_eq!(content.length().await.unwrap(), after_put_content);
        assert!(!metadata.has(metadata_length - 1).await.unwrap());
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(20),
                file_operation(&mut pool, path, FileOperation::Get("existing".into()))
            )
            .await
            .is_err(),
            "the mutation view must not change ordinary read wait policy"
        );
    }

    async fn memory_core_entry(last_used: u64) -> BackendEntry {
        BackendEntry {
            backend: Backend::Core(Box::new(
                centeral_core::log::CoreLog::memory().await.unwrap(),
            )),
            last_used,
        }
    }

    mod file_list_fold {
        use super::*;

        #[tokio::test]
        async fn listing_matches_buffered_hashes_for_empty_ordinary_and_mapped_files() {
            let (mut pool, path) = memory_drive_pool().await;
            assert!(
                list_files(&mut pool, path.clone(), "", 0)
                    .await
                    .unwrap()
                    .is_empty()
            );
            let drive = match pool
                .ensure(path.clone(), ResourceKind::Hyperdrive)
                .await
                .unwrap()
            {
                Backend::Drive(drive) => drive.as_ref().clone(),
                _ => panic!("expected drive"),
            };
            drive
                .put("/empty", b"", PutOptions::default())
                .await
                .unwrap();
            let bytes = (0..2 * hyperdrive_rs::BLOB_BLOCK_SIZE + 17)
                .map(|index| (index % 251) as u8)
                .collect::<Vec<_>>();
            drive
                .put("/資料/file", &bytes, PutOptions::default())
                .await
                .unwrap();
            drive.symlink("/link", "/empty", None).await.unwrap();
            let mut writer = drive
                .create_write_stream_with_options(
                    "/mapped",
                    hyperdrive_rs::WriteOptions {
                        block_map: true,
                        dedup: true,
                        ..hyperdrive_rs::WriteOptions::default()
                    },
                )
                .await
                .unwrap();
            for chunk in [b"ab".as_slice(), b"CDE", b"ab"] {
                writer.write(chunk).await.unwrap();
            }
            writer.finish().await.unwrap();
            for (prefix, max_entries) in [
                ("", 10),
                ("/mapped", 1),
                ("/missing", 0),
                ("/資料", 1),
                ("", 2),
            ] {
                let expected =
                    frozen_list_files(&mut pool, path.clone(), prefix, max_entries).await;
                let actual = list_files(&mut pool, path.clone(), prefix, max_entries).await;
                assert_eq!(actual, expected);
            }
            let files = list_files(&mut pool, path, "", 10).await.unwrap();
            assert_eq!(
                files,
                [
                    FileEntry {
                        path: "/empty".into(),
                        size: 0,
                        content_hash: hex::encode(Sha256::digest(b""))
                    },
                    FileEntry {
                        path: "/mapped".into(),
                        size: 7,
                        content_hash: hex::encode(Sha256::digest(b"abCDEab"))
                    },
                    FileEntry {
                        path: "/資料/file".into(),
                        size: bytes.len() as u64,
                        content_hash: hex::encode(Sha256::digest(&bytes))
                    },
                ]
            );
        }

        #[tokio::test]
        async fn cumulative_limit_follows_complete_read_and_keeps_file_error_precedence() {
            let (mut pool, path) = memory_drive_pool().await;
            let drive = match pool
                .ensure(path.clone(), ResourceKind::Hyperdrive)
                .await
                .unwrap()
            {
                Backend::Drive(drive) => drive.as_ref().clone(),
                _ => panic!("expected drive"),
            };
            let repeated = drive
                .put(
                    "/f00",
                    &vec![b'a'; BACKEND_FILE_RESPONSE_BYTES],
                    PutOptions::default(),
                )
                .await
                .unwrap();
            let full_files = BACKEND_FILE_LIST_HASH_BYTES / BACKEND_FILE_RESPONSE_BYTES;
            for index in 1..full_files {
                drive
                    .put_entry(&format!("/f{index:02}"), repeated.value.clone())
                    .await
                    .unwrap();
            }
            let remainder = BACKEND_FILE_LIST_HASH_BYTES % BACKEND_FILE_RESPONSE_BYTES;
            drive
                .put(
                    &format!("/f{full_files:02}"),
                    &vec![b'b'; remainder],
                    PutOptions::default(),
                )
                .await
                .unwrap();
            let expected = frozen_list_files(&mut pool, path.clone(), "", 100)
                .await
                .unwrap();
            assert_eq!(
                list_files(&mut pool, path.clone(), "", 100).await.unwrap(),
                expected
            );
            assert_eq!(
                expected.iter().map(|file| file.size).sum::<u64>(),
                BACKEND_FILE_LIST_HASH_BYTES as u64
            );

            let final_name = format!("/f{:02}", full_files + 1);
            let last = drive
                .put(&final_name, b"x", PutOptions::default())
                .await
                .unwrap();
            for (declared, expected_error) in [
                (
                    2,
                    "invalid Hyperblobs block map: blob contains 1 bytes but metadata declares 2"
                        .to_owned(),
                ),
                (
                    1,
                    format!("file list hashing exceeds {BACKEND_FILE_LIST_HASH_BYTES} bytes"),
                ),
                (
                    BACKEND_FILE_RESPONSE_BYTES as u64 + 1,
                    format!(
                        "resource limit exceeded: blob byteLength {} exceeds {BACKEND_FILE_RESPONSE_BYTES} bytes",
                        BACKEND_FILE_RESPONSE_BYTES + 1
                    ),
                ),
            ] {
                let mut value = last.value.clone();
                value.blob.as_mut().unwrap().byte_length = declared;
                drive.put_entry(&final_name, value).await.unwrap();
                let expected = frozen_list_files(&mut pool, path.clone(), "", 100)
                    .await
                    .unwrap_err();
                assert_eq!(expected, expected_error);
                let actual = list_files(&mut pool, path.clone(), "", 100)
                    .await
                    .unwrap_err();
                assert_eq!(actual, expected);
            }
        }

        // Frozen read behavior from a73a0c47.
        async fn frozen_list_files(
            backends: &mut BackendPool,
            path: PathBuf,
            prefix: &str,
            max_entries: usize,
        ) -> Result<Files, String> {
            let Backend::Drive(drive) =
                ensure_backend(backends, path, ResourceKind::Hyperdrive).await?
            else {
                return Err("resource is not a drive".into());
            };
            let entries = match drive
                .paths_prefix_limited_bytes("/", prefix, max_entries, BACKEND_FILE_PATH_BYTES)
                .await
            {
                Ok(entries) => entries,
                // A newly created Hyperdrive has a header but its `files` sub-tree has
                // no root until the first write. Its observable directory is empty.
                Err(error) if error.to_string().contains("tree has no root") => Vec::new(),
                Err(error) => return Err(error.to_string()),
            };
            let mut files = Vec::new();
            let mut hashed_bytes = 0usize;
            for path in entries {
                if files.len() >= max_entries {
                    return Err(format!("file list exceeds {max_entries} entries"));
                }
                if let Some(bytes) = drive
                    .get_limited(&path, BACKEND_FILE_RESPONSE_BYTES)
                    .await
                    .map_err(|error| error.to_string())?
                {
                    if hashed_bytes.saturating_add(bytes.len()) > BACKEND_FILE_LIST_HASH_BYTES {
                        return Err(format!(
                            "file list hashing exceeds {BACKEND_FILE_LIST_HASH_BYTES} bytes"
                        ));
                    }
                    hashed_bytes = hashed_bytes.saturating_add(bytes.len());
                    let size = bytes.len() as u64;
                    let mut hash = Sha256::new();
                    hash.update(&bytes);
                    files.push(FileEntry {
                        path,
                        size,
                        content_hash: hex::encode(hash.finalize()),
                    });
                }
            }
            Ok(files)
        }
    }

    async fn memory_drive_pool() -> (BackendPool, PathBuf) {
        let path = PathBuf::from("local-recovery-test");
        let mut pool = BackendPool::default();
        pool.entries.insert(
            path.clone(),
            BackendEntry {
                backend: Backend::Drive(Box::new(Hyperdrive::memory().await.unwrap())),
                last_used: 1,
            },
        );
        (pool, path)
    }

    #[tokio::test]
    async fn local_recovery_read_distinguishes_present_and_absent_files() {
        let (mut pool, path) = memory_drive_pool().await;
        let Backend::Drive(drive) = pool
            .ensure(path.clone(), ResourceKind::Hyperdrive)
            .await
            .unwrap()
        else {
            panic!("expected drive backend");
        };
        drive
            .put("present", b"retained bytes", PutOptions::default())
            .await
            .unwrap();

        let present = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            file_operation(
                &mut pool,
                path.clone(),
                FileOperation::GetLocalForRecovery("present".into()),
            ),
        )
        .await
        .expect("local recovery read must complete")
        .unwrap();
        assert!(matches!(present, FileResult::Value(Some(bytes)) if bytes == b"retained bytes"));

        let absent = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            file_operation(
                &mut pool,
                path,
                FileOperation::GetLocalForRecovery("absent".into()),
            ),
        )
        .await
        .expect("local recovery lookup must complete")
        .unwrap();
        assert!(matches!(absent, FileResult::Value(None)));
    }

    #[tokio::test]
    async fn local_recovery_read_errors_for_missing_content_without_changing_normal_wait() {
        let temp = tempfile::tempdir().unwrap();
        let resource = temp.path().join("resource");
        let drive = Hyperdrive::create(resource.join("drive")).await.unwrap();
        drive
            .put("note", b"original", PutOptions::default())
            .await
            .unwrap();
        assert!(drive.clear("note").await.unwrap());
        drive.close().await.unwrap();
        drop(drive);

        let worker = BackendWorker::start().unwrap();
        let read = |name: &str| FileOperation::GetLocalForRecovery(name.into());
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let missing = worker.file(resource.clone(), read("note")).await;
            assert_eq!(
                missing.err(),
                Some(hyperdrive_rs::Error::BlockNotAvailable.to_string())
            );
            let absent = worker.file(resource.clone(), read("absent")).await.unwrap();
            assert!(matches!(absent, FileResult::Value(None)));

            let normal = tokio::time::timeout(
                std::time::Duration::from_millis(20),
                worker.file(resource.clone(), FileOperation::Get("note".into())),
            )
            .await;
            assert!(normal.is_err(), "ordinary reads retain their wait policy");

            let repair = FileOperation::Put("note".into(), Arc::new(Vec::new()));
            let result = worker.file(resource.clone(), repair).await.unwrap();
            assert!(matches!(result, FileResult::Applied));
        })
        .await
        .expect("the local read and the repair after a cancelled ordinary read must finish");
        worker.shutdown().await.unwrap();
        drop(worker);

        let reopened = BackendWorker::start().unwrap();
        let recovered = reopened.file(resource, read("note")).await.unwrap();
        assert!(matches!(recovered, FileResult::Value(Some(bytes)) if bytes.is_empty()));
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn local_recovery_read_errors_for_missing_metadata_without_waiting() {
        let (mut pool, path) = memory_drive_pool().await;
        let Backend::Drive(drive) = pool
            .ensure(path.clone(), ResourceKind::Hyperdrive)
            .await
            .unwrap()
        else {
            panic!("expected drive backend");
        };
        drive
            .put("present", b"retained bytes", PutOptions::default())
            .await
            .unwrap();
        let length = drive.metadata_core().length().await.unwrap();
        assert!(length > 1);
        drive
            .metadata_core()
            .clear(length - 1, length)
            .await
            .unwrap();
        drive.clear_read_cache().await;

        let local = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            file_operation(
                &mut pool,
                path,
                FileOperation::GetLocalForRecovery("present".into()),
            ),
        )
        .await
        .expect("missing local metadata must not wait for replication");
        assert!(local.is_err(), "unavailable metadata is not an absent file");
    }

    #[tokio::test]
    async fn backend_pool_evicts_least_recently_used_handle() {
        let mut pool = BackendPool::default();
        pool.entries
            .insert(PathBuf::from("recent"), memory_core_entry(30).await);
        pool.entries
            .insert(PathBuf::from("oldest"), memory_core_entry(10).await);
        pool.entries
            .insert(PathBuf::from("middle"), memory_core_entry(20).await);

        pool.evict_least_recently_used();

        assert_eq!(pool.entries.len(), 2);
        assert!(!pool.entries.contains_key(&PathBuf::from("oldest")));
        assert!(pool.entries.contains_key(&PathBuf::from("middle")));
        assert!(pool.entries.contains_key(&PathBuf::from("recent")));
    }

    #[tokio::test]
    async fn mapped_file_ranges_do_not_wait_for_missing_predecessor_content() {
        let temp = tempfile::tempdir().unwrap();
        let resource = temp.path().join("resource");
        let drive = Hyperdrive::create(resource.join("drive")).await.unwrap();
        let first = drive.content_core().length().await.unwrap();
        let mut writer = drive
            .create_write_stream_with_options(
                "mapped",
                hyperdrive_rs::WriteOptions {
                    block_map: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        writer.write(b"A").await.unwrap();
        writer.write(b"B").await.unwrap();
        writer.write(b"C").await.unwrap();
        let blob = writer.finish().await.unwrap().value.blob.unwrap();
        assert!(blob.is_block_map());

        // Keep the map and B. A precedes the interior read; C precedes exact EOF.
        let content = drive.content_core();
        content.clear(first, first + 1).await.unwrap();
        content.clear(first + 2, first + 3).await.unwrap();
        assert!(!content.has(first).await.unwrap());
        assert!(content.has(first + 1).await.unwrap());
        assert!(!content.has(first + 2).await.unwrap());
        assert!(content.has(blob.block_offset).await.unwrap());
        drive.close().await.unwrap();
        drop(drive);

        let worker = BackendWorker::start().unwrap();
        let read = |offset, length| {
            worker.file(
                resource.clone(),
                FileOperation::GetRange("mapped".into(), offset, length),
            )
        };
        let completed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let interior = read(1, 1).await.unwrap();
            assert!(matches!(interior, FileResult::Value(Some(bytes)) if bytes == b"B"));
            for (offset, length) in [(1, 0), (3, 0), (3, 1)] {
                let result = read(offset, length).await.unwrap();
                assert!(matches!(result, FileResult::Value(Some(bytes)) if bytes.is_empty()));
            }
            for length in [0, 1] {
                assert_eq!(
                    read(4, length).await.err().as_deref(),
                    Some("file range starts past the end of the file")
                );
            }
        })
        .await;
        worker.shutdown().await.unwrap();
        completed.expect("mapped range and EOF checks must finish using the local map and B");
    }

    #[tokio::test]
    async fn file_ranges_use_logical_lengths_for_deduplicated_block_maps() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("drive");
        let mut pool = BackendPool::default();
        let block: Vec<u8> = (0..65536).map(|index| (index % 251) as u8).collect();
        let mut expected = block.clone();
        expected.extend_from_slice(&block);
        expected.extend_from_slice(&[0xE2; 9]);
        let Backend::Drive(drive) = pool
            .ensure(path.clone(), ResourceKind::Hyperdrive)
            .await
            .unwrap()
        else {
            panic!("expected drive backend");
        };
        let entry = drive
            .put_with_write_options(
                "mapped",
                &expected,
                hyperdrive_rs::WriteOptions {
                    dedup: true,
                    block_map: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let blob = entry.value.blob.as_ref().unwrap();
        assert!(blob.is_block_map());
        assert!(blob.byte_length < expected.len() as u64);
        assert_eq!(drive.get("mapped").await.unwrap().unwrap(), expected);
        for (offset, length) in [
            (65520, 32),
            (70000, 32),
            (expected.len() as u64 - 4, 12),
            (expected.len() as u64, 1),
            (70000, 0),
        ] {
            let result = file_operation(
                &mut pool,
                path.clone(),
                FileOperation::GetRange("mapped".into(), offset, length),
            )
            .await
            .unwrap();
            let end = (offset as usize + length as usize).min(expected.len());
            assert!(
                matches!(result, FileResult::Value(Some(bytes)) if bytes == expected[offset as usize..end])
            );
        }
        assert!(
            file_operation(
                &mut pool,
                path.clone(),
                FileOperation::GetRange("mapped".into(), expected.len() as u64 + 1, 1)
            )
            .await
            .is_err()
        );

        let source = Hyperdrive::create(temp.path().join("source"))
            .await
            .unwrap();
        let mut mirrored = vec![0; 512 * 1024];
        mirrored.extend_from_slice(&[0xA5; 17]);
        let metadata = serde_json::json!({"revision": 1});
        source
            .put(
                "/mirrored",
                &mirrored,
                PutOptions {
                    executable: true,
                    metadata: Some(metadata.clone()),
                },
            )
            .await
            .unwrap();
        let Backend::Drive(drive) = pool
            .ensure(path.clone(), ResourceKind::Hyperdrive)
            .await
            .unwrap()
        else {
            panic!("expected drive backend");
        };
        let before = drive.content_core().length().await.unwrap();
        let (report, progress) = source
            .mirror_with_progress(
                drive,
                hyperdrive_rs::MirrorOptions {
                    dedup: true,
                    prune: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            (
                report.count.files,
                report.count.add,
                report.count.change,
                report.count.remove
            ),
            (1, 1, 0, 0)
        );
        assert_eq!(
            (report.bytes_added, report.bytes_removed),
            (mirrored.len() as u64, 0)
        );
        assert!(progress.preloaded && progress.finished);
        assert_eq!(progress.download_progress, 1.0);
        let version = drive.version().await.unwrap();
        let blocks = drive.content_core().length().await.unwrap();
        assert_eq!(blocks, before + 3);
        source.close().await.unwrap();
        drop(source);

        let listing = [
            ("/mapped", expected.as_slice()),
            ("/mirrored", mirrored.as_slice()),
        ]
        .map(|(path, bytes)| FileEntry {
            path: path.into(),
            size: bytes.len() as u64,
            content_hash: hex::encode(Sha256::digest(bytes)),
        });
        assert_eq!(
            list_files(&mut pool, path.clone(), "", 2).await.unwrap(),
            listing
        );
        let short = b"short";
        file_operation(
            &mut pool,
            path.clone(),
            FileOperation::Put("/mirrored".into(), Arc::new(short.to_vec())),
        )
        .await
        .unwrap();
        assert_eq!(
            list_files(&mut pool, path.clone(), "/mirrored", 1)
                .await
                .unwrap(),
            [FileEntry {
                path: "/mirrored".into(),
                size: short.len() as u64,
                content_hash: hex::encode(Sha256::digest(short)),
            }]
        );

        let Backend::Drive(drive) = pool
            .ensure(path.clone(), ResourceKind::Hyperdrive)
            .await
            .unwrap()
        else {
            panic!("expected drive backend");
        };
        assert_eq!(drive.content_core().length().await.unwrap(), blocks + 1);
        drive.truncate(version, None).await.unwrap();
        drive.close().await.unwrap();
        drop(pool);

        let mut reopened = BackendPool::default();
        assert_eq!(
            list_files(&mut reopened, path.clone(), "", 2)
                .await
                .unwrap(),
            listing
        );
        let Backend::Drive(drive) = reopened
            .ensure(path, ResourceKind::Hyperdrive)
            .await
            .unwrap()
        else {
            panic!("expected drive backend");
        };
        assert_eq!(drive.version().await.unwrap(), version);
        assert_eq!(drive.content_core().length().await.unwrap(), blocks);
        assert_eq!(drive.entry("/mapped", false).await.unwrap().unwrap(), entry);
        assert_eq!(drive.get("/mapped").await.unwrap().unwrap(), expected);
        let value = drive
            .entry("/mirrored", false)
            .await
            .unwrap()
            .unwrap()
            .value;
        assert!(value.executable);
        assert_eq!(value.metadata, Some(metadata));
        let map = value.blob.unwrap();
        assert!(map.is_block_map());
        assert_eq!((map.block_offset, map.block_length), (before + 2, 1));
        // /mapped occupies blocks 0..3. The v0 map references (3, 524288) and (4, 17).
        let map_bytes = drive
            .content_core()
            .get(map.block_offset)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(map.byte_length, map_bytes.len() as u64);
        assert_eq!(map_bytes, [0, 2, 3, 0xfe, 0, 0, 8, 0, 4, 17]);
        assert_eq!(drive.get("/mirrored").await.unwrap().unwrap(), mirrored);
        drive.close().await.unwrap();
    }
}
