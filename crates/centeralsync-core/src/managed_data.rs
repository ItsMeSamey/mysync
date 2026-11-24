//! A data-only bridge for an already approved managed attachment.
//! Implementations retain the actual Provider lease. This interface is not an
//! authority token and contains no registration, sharing or account operations.
use centeral_sdk::managed_sync::ManagedSyncBundle;
use centeral_sdk::{Client, ValueRange};
use std::{future::Future, pin::Pin, sync::Arc};

pub type DataFuture<'a, T> = Pin<Box<dyn Future<Output = centeral_sdk::Result<T>> + Send + 'a>>;

/// The trusted Centeral runtime adapts its scoped execution lease here. Every
/// operation must recheck that lease at dispatch and retain in-flight ownership
/// through drain. A successful bundle observation does not authorize later RPCs.
pub trait ManagedDataTransport: Send + Sync {
    fn bundle(&self) -> DataFuture<'_, ManagedSyncBundle>;
    fn file_get<'a>(&'a self, path: &'a str) -> DataFuture<'a, Option<Vec<u8>>>;
    fn file_put<'a>(&'a self, path: &'a str, bytes: Vec<u8>) -> DataFuture<'a, ()>;
    fn manifest_get_range<'a>(
        &'a self,
        offset: u64,
        length: u32,
        expected_hash: Option<&'a str>,
    ) -> DataFuture<'a, ValueRange>;
    fn entries_read(&self, start: u64, limit: u32) -> DataFuture<'_, Vec<Vec<u8>>>;
    fn entries_append(&self, entry: Vec<u8>) -> DataFuture<'_, ()>;
}

pub(super) trait SyncDataClient: Send + Sync {
    fn check_local(&self) -> DataFuture<'_, ()>;
    fn file_get<'a>(&'a self, id: &'a str, path: &'a str) -> DataFuture<'a, Option<Vec<u8>>>;
    fn file_put<'a>(&'a self, id: &'a str, path: &'a str, bytes: Vec<u8>) -> DataFuture<'a, ()>;
    fn kv_get_snapshot_range<'a>(
        &'a self,
        id: &'a str,
        key: &'a str,
        offset: u64,
        length: u32,
        expected_hash: Option<&'a str>,
    ) -> DataFuture<'a, ValueRange>;
    fn log_read<'a>(&'a self, id: &'a str, start: u64, limit: u32) -> DataFuture<'a, Vec<Vec<u8>>>;
    fn log_append<'a>(&'a self, id: &'a str, entry: Vec<u8>) -> DataFuture<'a, ()>;
}

impl SyncDataClient for Client {
    fn check_local(&self) -> DataFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn file_get<'a>(&'a self, id: &'a str, path: &'a str) -> DataFuture<'a, Option<Vec<u8>>> {
        Box::pin(Client::file_get(self, id, path))
    }
    fn file_put<'a>(&'a self, id: &'a str, path: &'a str, bytes: Vec<u8>) -> DataFuture<'a, ()> {
        Box::pin(Client::file_put(self, id, path, bytes))
    }
    fn kv_get_snapshot_range<'a>(
        &'a self,
        id: &'a str,
        key: &'a str,
        offset: u64,
        length: u32,
        expected_hash: Option<&'a str>,
    ) -> DataFuture<'a, ValueRange> {
        Box::pin(Client::kv_get_snapshot_range(
            self,
            id,
            key,
            offset,
            length,
            expected_hash,
        ))
    }
    fn log_read<'a>(&'a self, id: &'a str, start: u64, limit: u32) -> DataFuture<'a, Vec<Vec<u8>>> {
        Box::pin(Client::log_read(self, id, start, limit))
    }
    fn log_append<'a>(&'a self, id: &'a str, entry: Vec<u8>) -> DataFuture<'a, ()> {
        Box::pin(Client::log_append(self, id, entry))
    }
}

pub(super) enum EngineDataClient {
    Ordinary(Client),
    Native {
        client: Client,
        session: Arc<tokio::sync::Mutex<centeral_sdk::native_folder_session::NativeFolderSession>>,
        attachment: String,
    },
    Managed {
        run: Arc<super::managed_existing::ManagedRun>,
    },
}

impl EngineDataClient {
    pub(super) fn ordinary_metadata(&self) -> Option<&Client> {
        match self {
            Self::Ordinary(client) | Self::Native { client, .. } => Some(client),
            Self::Managed { .. } => None,
        }
    }
    async fn native_request(
        &self,
        request: centeral_sdk::protocol::Request,
    ) -> centeral_sdk::Result<centeral_sdk::protocol::Response> {
        let Self::Native {
            session,
            attachment,
            ..
        } = self
        else {
            return Err(centeral_sdk::Error::Protocol(
                "native execution transport absent".into(),
            ));
        };
        session.lock().await.request(attachment, request).await
    }

    fn check(&self, id: &str, suffix: &str, write: bool) -> centeral_sdk::Result<()> {
        if let Self::Managed { run } = self {
            let set_id = run.binding.approval.intent.descriptor.set_id();
            let mode = super::managed_existing::mode(&run.binding.approval)
                .map_err(|e| centeral_sdk::Error::Protocol(e.to_string()))?;
            if id != format!("sync/{set_id}/{suffix}") || (write && !mode.publishes()) {
                return Err(centeral_sdk::Error::Protocol(
                    "managed folder operation is outside its approved bundle or direction".into(),
                ));
            }
        }
        Ok(())
    }
}

impl SyncDataClient for EngineDataClient {
    fn check_local(&self) -> DataFuture<'_, ()> {
        Box::pin(async move {
            match self {
                Self::Ordinary(_) => Ok(()),
                Self::Native { session, .. } => {
                    if session.lock().await.abort_handle().is_closed() {
                        Err(centeral_sdk::Error::Protocol(
                            "original native session retired".into(),
                        ))
                    } else {
                        Ok(())
                    }
                }
                Self::Managed { run } => run
                    .check()
                    .await
                    .map_err(|e| centeral_sdk::Error::Protocol(e.to_string())),
            }
        })
    }
    fn file_get<'a>(&'a self, id: &'a str, path: &'a str) -> DataFuture<'a, Option<Vec<u8>>> {
        Box::pin(async move {
            self.check(id, "files", false)?;
            match self {
                Self::Ordinary(c) => c.file_get(id, path).await,
                Self::Native { .. } => match self
                    .native_request(centeral_sdk::protocol::Request::FileGet {
                        resource_id: id.into(),
                        path: path.into(),
                    })
                    .await?
                {
                    centeral_sdk::protocol::Response::Value(value) => Ok(value),
                    _ => Err(native_response_error()),
                },
                Self::Managed { run } => run.transport.file_get(path).await,
            }
        })
    }
    fn file_put<'a>(&'a self, id: &'a str, path: &'a str, bytes: Vec<u8>) -> DataFuture<'a, ()> {
        Box::pin(async move {
            self.check(id, "files", true)?;
            match self {
                Self::Ordinary(c) => c.file_put(id, path, bytes).await,
                Self::Native { .. } => match self
                    .native_request(centeral_sdk::protocol::Request::FilePut {
                        resource_id: id.into(),
                        path: path.into(),
                        bytes,
                    })
                    .await?
                {
                    centeral_sdk::protocol::Response::Applied => Ok(()),
                    _ => Err(native_response_error()),
                },
                Self::Managed { run } => run.transport.file_put(path, bytes).await,
            }
        })
    }
    fn kv_get_snapshot_range<'a>(
        &'a self,
        id: &'a str,
        key: &'a str,
        offset: u64,
        length: u32,
        expected_hash: Option<&'a str>,
    ) -> DataFuture<'a, ValueRange> {
        Box::pin(async move {
            self.check(id, "manifest", false)?;
            match self {
                Self::Ordinary(c) => {
                    c.kv_get_snapshot_range(id, key, offset, length, expected_hash)
                        .await
                }
                Self::Native { .. } => match self
                    .native_request(centeral_sdk::protocol::Request::KvGetSnapshotRange {
                        resource_id: id.into(),
                        key: key.into(),
                        offset,
                        length,
                        expected_hash: expected_hash.map(str::to_owned),
                    })
                    .await?
                {
                    centeral_sdk::protocol::Response::ValueRange(value) => Ok(value),
                    _ => Err(native_response_error()),
                },
                Self::Managed { run } => {
                    if key != super::MANIFEST_KEY {
                        return Err(centeral_sdk::Error::Protocol(
                            "unsupported managed manifest key".into(),
                        ));
                    }
                    run.transport
                        .manifest_get_range(offset, length, expected_hash)
                        .await
                }
            }
        })
    }
    fn log_read<'a>(&'a self, id: &'a str, start: u64, limit: u32) -> DataFuture<'a, Vec<Vec<u8>>> {
        Box::pin(async move {
            self.check(id, "entries", false)?;
            match self {
                Self::Ordinary(c) => c.log_read(id, start, limit).await,
                Self::Native { .. } => match self
                    .native_request(centeral_sdk::protocol::Request::LogRead {
                        resource_id: id.into(),
                        start,
                        limit,
                    })
                    .await?
                {
                    centeral_sdk::protocol::Response::Blocks(value) => Ok(value),
                    _ => Err(native_response_error()),
                },
                Self::Managed { run } => run.transport.entries_read(start, limit).await,
            }
        })
    }
    fn log_append<'a>(&'a self, id: &'a str, entry: Vec<u8>) -> DataFuture<'a, ()> {
        Box::pin(async move {
            self.check(id, "entries", true)?;
            match self {
                Self::Ordinary(c) => c.log_append(id, entry).await,
                Self::Native { .. } => match self
                    .native_request(centeral_sdk::protocol::Request::LogAppend {
                        resource_id: id.into(),
                        block: entry,
                    })
                    .await?
                {
                    centeral_sdk::protocol::Response::Applied => Ok(()),
                    _ => Err(native_response_error()),
                },
                Self::Managed { run } => run.transport.entries_append(entry).await,
            }
        })
    }
}

fn native_response_error() -> centeral_sdk::Error {
    centeral_sdk::Error::Protocol("native folder response kind changed".into())
}
