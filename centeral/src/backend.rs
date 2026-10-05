//! Dedicated storage actor. Non-Send Hypercore/Hyperdrive handles stay on one thread.

use centeral_sdk::protocol::{FileEntry, ResourceKind};
use hyperdrive_rs::{Hyperdrive, PutOptions};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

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
}

struct QueuedCommand {
    command: Command,
    byte_permit: OwnedSemaphorePermit,
}

struct BackendReply<T> {
    result: Result<T, String>,
    _byte_permit: OwnedSemaphorePermit,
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
    GetRange(String, u64, u32),
    Delete(String),
}

pub enum FileResult {
    Applied,
    Value(Option<Vec<u8>>),
}

impl BackendWorker {
    pub fn start() -> Result<Self, String> {
        let (sender, mut receiver) = mpsc::channel(BACKEND_QUEUE_COMMANDS);
        let queue_bytes = Arc::new(Semaphore::new(BACKEND_QUEUE_BYTES));
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("centeral-storage".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready_tx.send(Err(format!("build storage runtime: {error}")));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(()));
                runtime.block_on(async move {
                    let mut backends = BackendPool::default();
                    while let Some(queued) = receiver.recv().await {
                        let QueuedCommand {
                            command,
                            byte_permit,
                        } = queued;
                        match command {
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
                                reply,
                            } => {
                                let result = read_blocks(&mut backends, path, start, limit).await;
                                send_backend_reply(reply, result, byte_permit);
                            }
                            Command::File {
                                path,
                                operation,
                                reply,
                            } => {
                                let result = file_operation(&mut backends, path, operation).await;
                                send_backend_reply(reply, result, byte_permit);
                            }
                            Command::Files {
                                path,
                                prefix,
                                max_entries,
                                reply,
                            } => {
                                let result =
                                    list_files(&mut backends, path, &prefix, max_entries).await;
                                send_backend_reply(reply, result, byte_permit);
                            }
                            Command::ValidateFilePaths {
                                path,
                                max_entries,
                                reply,
                            } => {
                                let result =
                                    validate_file_paths(&mut backends, path, max_entries).await;
                                send_backend_reply(reply, result, byte_permit);
                            }
                            Command::FilePathsPage {
                                path,
                                after,
                                max_entries,
                                reply,
                            } => {
                                let result = list_file_paths_page(
                                    &mut backends,
                                    path,
                                    after.as_deref(),
                                    max_entries,
                                )
                                .await;
                                send_backend_reply(reply, result, byte_permit);
                            }
                            Command::Close { path, reply } => {
                                backends.close(&path);
                                send_backend_reply(reply, Ok(()), byte_permit);
                            }
                        }
                    }
                });
            })
            .map_err(|error| format!("start storage worker: {error}"))?;
        ready_rx
            .recv()
            .map_err(|_| "storage worker stopped during startup".to_string())??;
        Ok(Self {
            sender,
            queue_bytes,
        })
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
            FileOperation::Get(_) => BACKEND_FILE_RESPONSE_BYTES,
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
        let byte_permit = self
            .queue_bytes
            .clone()
            .acquire_many_owned(permits)
            .await
            .map_err(|_| "storage worker stopped".to_string())?;
        let (reply, receive) = oneshot::channel();
        self.sender
            .send(QueuedCommand {
                command: command(reply),
                byte_permit,
            })
            .await
            .map_err(|_| "storage worker stopped".to_string())?;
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
            .put(&name, bytes.as_slice(), PutOptions::default())
            .await
            .map(|_| FileResult::Applied)
            .map_err(|error| error.to_string()),
        FileOperation::Get(name) => drive
            .get_limited(&name, BACKEND_FILE_RESPONSE_BYTES)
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
            // Mapped blobs store the map's size, so a logical range probe is
            // required to distinguish exact EOF from a start past EOF.
            let past_end = if blob.is_block_map() {
                offset > 0
                    && drive
                        .get_range(&name, offset - 1, Some(offset - 1))
                        .await
                        .map_err(|error| error.to_string())?
                        .is_some_and(|bytes| bytes.is_empty())
            } else {
                offset > blob.byte_length
            };
            if past_end {
                return Err("file range starts past the end of the file".into());
            }
            if length == 0 {
                return Ok(FileResult::Value(Some(Vec::new())));
            }
            let end = offset
                .checked_add(u64::from(length))
                .ok_or_else(|| "file read range overflowed".to_string())?
                - 1;
            drive
                .get_range(&name, offset, Some(end))
                .await
                .map(FileResult::Value)
                .map_err(|error| error.to_string())
        }
        FileOperation::Delete(name) => drive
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

#[cfg(test)]
mod tests {
    use super::*;

    async fn memory_core_entry(last_used: u64) -> BackendEntry {
        BackendEntry {
            backend: Backend::Core(Box::new(
                centeral_core::log::CoreLog::memory().await.unwrap(),
            )),
            last_used,
        }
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
        let blob = entry.value.blob.unwrap();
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
                path,
                FileOperation::GetRange("mapped".into(), expected.len() as u64 + 1, 1)
            )
            .await
            .is_err()
        );
    }
}
