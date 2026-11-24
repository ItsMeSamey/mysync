//! Trusted in-process bridge. This cannot be constructed from an IPC endpoint.
use centeral::service::{ManagedSyncCycle, ManagedSyncOperation, ManagedSyncReply};
use centeral_sdk::{Error, ValueRange, managed_sync::ManagedSyncBundle, protocol::Response};
use centeralsync_core::{DataFuture, ManagedDataTransport};

pub struct CycleTransport {
    cycle: ManagedSyncCycle,
}

impl CycleTransport {
    pub fn new(cycle: ManagedSyncCycle) -> Self {
        Self { cycle }
    }

    /// Caller must first await the actual engine work and drop all engine/Arc
    /// owners. This receipt covers cleanup, not whether synchronization succeeded.
    pub async fn finish(
        self,
        local_cleanup: Result<(), String>,
        completion: Option<centeral_sdk::folder_run::FolderRunCompletion>,
    ) -> Result<(), String> {
        self.cycle
            .finish_with_observation(local_cleanup, completion)
            .await
            .map_err(|response| response_error(*response).to_string())
    }

    async fn execute(
        &self,
        operation: ManagedSyncOperation,
    ) -> centeral_sdk::Result<ManagedSyncReply> {
        self.cycle
            .execute(operation)
            .await
            .map_err(|response| response_error(*response))
    }
}

fn response_error(response: Response) -> Error {
    match response {
        Response::Error { code, message } => Error::Protocol(format!("{code}: {message}")),
        _ => Error::Protocol("Unexpected internal managed-sync response variant".into()),
    }
}
fn wrong_reply() -> Error {
    Error::Protocol("Unexpected internal managed-sync data reply variant".into())
}

impl ManagedDataTransport for CycleTransport {
    fn bundle(&self) -> DataFuture<'_, ManagedSyncBundle> {
        Box::pin(async move {
            match self.execute(ManagedSyncOperation::Bundle).await? {
                ManagedSyncReply::Bundle(bundle) => Ok(*bundle),
                _ => Err(wrong_reply()),
            }
        })
    }
    fn file_get<'a>(&'a self, path: &'a str) -> DataFuture<'a, Option<Vec<u8>>> {
        Box::pin(async move {
            match self
                .execute(ManagedSyncOperation::FileGet { path: path.into() })
                .await?
            {
                ManagedSyncReply::Value(value) => Ok(value),
                _ => Err(wrong_reply()),
            }
        })
    }
    fn file_put<'a>(&'a self, path: &'a str, bytes: Vec<u8>) -> DataFuture<'a, ()> {
        Box::pin(async move {
            match self
                .execute(ManagedSyncOperation::FilePut {
                    path: path.into(),
                    bytes,
                })
                .await?
            {
                ManagedSyncReply::Applied => Ok(()),
                _ => Err(wrong_reply()),
            }
        })
    }
    fn manifest_get_range<'a>(
        &'a self,
        offset: u64,
        length: u32,
        expected_hash: Option<&'a str>,
    ) -> DataFuture<'a, ValueRange> {
        Box::pin(async move {
            match self
                .execute(ManagedSyncOperation::ManifestGetRange {
                    offset,
                    length,
                    expected_hash: expected_hash.map(str::to_owned),
                })
                .await?
            {
                ManagedSyncReply::ValueRange(value) => Ok(value),
                _ => Err(wrong_reply()),
            }
        })
    }
    fn entries_read(&self, start: u64, limit: u32) -> DataFuture<'_, Vec<Vec<u8>>> {
        Box::pin(async move {
            match self
                .execute(ManagedSyncOperation::EntriesRead { start, limit })
                .await?
            {
                ManagedSyncReply::Blocks(value) => Ok(value),
                _ => Err(wrong_reply()),
            }
        })
    }
    fn entries_append(&self, entry: Vec<u8>) -> DataFuture<'_, ()> {
        Box::pin(async move {
            match self
                .execute(ManagedSyncOperation::EntriesAppend { entry })
                .await?
            {
                ManagedSyncReply::Applied => Ok(()),
                _ => Err(wrong_reply()),
            }
        })
    }
}
