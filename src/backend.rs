//! Dedicated storage actor. Non-Send Hypercore/Hyperdrive handles stay on one thread.

use centeral_sdk::protocol::ResourceKind;
use hyperdrive_rs::{Hyperdrive, PutOptions};
use std::collections::HashMap;
use std::path::PathBuf;
use tokio::sync::{mpsc, oneshot};

type Files = Vec<(String, Vec<u8>)>;

#[derive(Clone)]
pub struct BackendWorker {
    sender: mpsc::UnboundedSender<Command>,
}

enum Command {
    Create {
        path: PathBuf,
        kind: ResourceKind,
        reply: oneshot::Sender<Result<String, String>>,
    },
    Append {
        path: PathBuf,
        block: Vec<u8>,
        reply: oneshot::Sender<Result<u64, String>>,
    },
    Blocks {
        path: PathBuf,
        start: u64,
        limit: u32,
        reply: oneshot::Sender<Result<Vec<Vec<u8>>, String>>,
    },
    File {
        path: PathBuf,
        operation: FileOperation,
        reply: oneshot::Sender<Result<FileResult, String>>,
    },
    Files {
        path: PathBuf,
        reply: oneshot::Sender<Result<Files, String>>,
    },
}

enum Backend {
    Core(Box<centeral_core::log::CoreLog>),
    Drive(Box<Hyperdrive>),
}

#[derive(Clone)]
pub enum FileOperation {
    Put(String, Vec<u8>),
    Get(String),
    Delete(String),
}

pub enum FileResult {
    Applied,
    Value(Option<Vec<u8>>),
}

impl BackendWorker {
    pub fn start() -> Result<Self, String> {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("centeral-storage".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("storage runtime");
                runtime.block_on(async move {
                    let mut backends = HashMap::<PathBuf, Backend>::new();
                    while let Some(command) = receiver.recv().await {
                        match command {
                            Command::Create { path, kind, reply } => {
                                let result = ensure_backend(&mut backends, path, kind).await.map(
                                    |backend| match backend {
                                        Backend::Core(core) => hex::encode(core.key()),
                                        Backend::Drive(drive) => hex::encode(drive.key()),
                                    },
                                );
                                let _ = reply.send(result);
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
                                let _ = reply.send(result);
                            }
                            Command::Blocks {
                                path,
                                start,
                                limit,
                                reply,
                            } => {
                                let result = read_blocks(&mut backends, path, start, limit).await;
                                let _ = reply.send(result);
                            }
                            Command::File {
                                path,
                                operation,
                                reply,
                            } => {
                                let result = file_operation(&mut backends, path, operation).await;
                                let _ = reply.send(result);
                            }
                            Command::Files { path, reply } => {
                                let result = list_files(&mut backends, path).await;
                                let _ = reply.send(result);
                            }
                        }
                    }
                });
            })
            .map_err(|error| format!("start storage worker: {error}"))?;
        Ok(Self { sender })
    }

    pub async fn create(&self, path: PathBuf, kind: ResourceKind) -> Result<String, String> {
        self.call(|reply| Command::Create { path, kind, reply })
            .await
    }

    pub async fn append(&self, path: PathBuf, block: Vec<u8>) -> Result<u64, String> {
        self.call(|reply| Command::Append { path, block, reply })
            .await
    }

    pub async fn blocks(
        &self,
        path: PathBuf,
        start: u64,
        limit: u32,
    ) -> Result<Vec<Vec<u8>>, String> {
        self.call(|reply| Command::Blocks {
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
        self.call(|reply| Command::File {
            path,
            operation,
            reply,
        })
        .await
    }

    pub async fn files(&self, path: PathBuf) -> Result<Files, String> {
        self.call(|reply| Command::Files { path, reply }).await
    }

    async fn call<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<Result<T, String>>) -> Command,
    ) -> Result<T, String> {
        let (reply, receive) = oneshot::channel();
        self.sender
            .send(command(reply))
            .map_err(|_| "storage worker stopped".to_string())?;
        receive
            .await
            .map_err(|_| "storage worker dropped its reply".to_string())?
    }
}

async fn ensure_backend(
    backends: &mut HashMap<PathBuf, Backend>,
    path: PathBuf,
    kind: ResourceKind,
) -> Result<&mut Backend, String> {
    if !backends.contains_key(&path) {
        let backend = match kind {
            ResourceKind::Hyperdrive | ResourceKind::BlobStore => Backend::Drive(Box::new(
                Hyperdrive::create(path.join("drive"))
                    .await
                    .map_err(|error| error.to_string())?,
            )),
            ResourceKind::KeyValue | ResourceKind::AppendOnlyLog => Backend::Core(Box::new(
                centeral_core::log::CoreLog::create(path.join("core"))
                    .await
                    .map_err(|error| error.to_string())?,
            )),
        };
        backends.insert(path.clone(), backend);
    }
    backends
        .get_mut(&path)
        .ok_or_else(|| "storage backend disappeared".to_string())
}

async fn read_blocks(
    backends: &mut HashMap<PathBuf, Backend>,
    path: PathBuf,
    start: u64,
    limit: u32,
) -> Result<Vec<Vec<u8>>, String> {
    let Backend::Core(core) = ensure_backend(backends, path, ResourceKind::AppendOnlyLog).await?
    else {
        return Err("resource is not a core".into());
    };
    let end = core
        .len()
        .min(start.saturating_add(limit.min(10_000) as u64));
    let mut blocks = Vec::with_capacity(end.saturating_sub(start) as usize);
    for index in start..end {
        if let Some(block) = core.get(index).await.map_err(|error| error.to_string())? {
            blocks.push(block);
        }
    }
    Ok(blocks)
}

async fn file_operation(
    backends: &mut HashMap<PathBuf, Backend>,
    path: PathBuf,
    operation: FileOperation,
) -> Result<FileResult, String> {
    let Backend::Drive(drive) = ensure_backend(backends, path, ResourceKind::Hyperdrive).await?
    else {
        return Err("resource is not a drive".into());
    };
    match operation {
        FileOperation::Put(name, bytes) => drive
            .put(&name, &bytes, PutOptions::default())
            .await
            .map(|_| FileResult::Applied)
            .map_err(|error| error.to_string()),
        FileOperation::Get(name) => drive
            .get(&name)
            .await
            .map(FileResult::Value)
            .map_err(|error| error.to_string()),
        FileOperation::Delete(name) => drive
            .delete(&name)
            .await
            .map(|_| FileResult::Applied)
            .map_err(|error| error.to_string()),
    }
}

async fn list_files(
    backends: &mut HashMap<PathBuf, Backend>,
    path: PathBuf,
) -> Result<Files, String> {
    let Backend::Drive(drive) = ensure_backend(backends, path, ResourceKind::Hyperdrive).await?
    else {
        return Err("resource is not a drive".into());
    };
    let entries = match drive
        .list("/", hyperdrive_rs::ListOptions { recursive: true })
        .await
    {
        Ok(entries) => entries,
        // A newly created Hyperdrive has a header but its `files` sub-tree has
        // no root until the first write. Its observable directory is empty.
        Err(error) if error.to_string().contains("tree has no root") => Vec::new(),
        Err(error) => return Err(error.to_string()),
    };
    let mut files = Vec::new();
    for entry in entries {
        if let Some(bytes) = drive
            .get(&entry.key)
            .await
            .map_err(|error| error.to_string())?
        {
            files.push((entry.key, bytes));
        }
    }
    Ok(files)
}
