use crate::{Error, Result};
use hypercore::{Hypercore, HypercoreBuilder, Storage};
use std::path::{Path, PathBuf};

/// A genuine Hypercore 10-compatible append-only binary log.
///
/// Blocks are intentionally opaque. JavaScript consumers open the core with
/// `valueEncoding: "binary"` and decode the selected Centeral protocol.
pub struct CoreLog {
    core: Hypercore,
    path: Option<PathBuf>,
}

impl CoreLog {
    pub async fn create(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        tokio::fs::create_dir_all(&path).await?;
        let storage = Storage::new_disk(&path, false)
            .await
            .map_err(|e| Error::InvalidInput(format!("Hypercore storage: {e}")))?;
        let core = HypercoreBuilder::new(storage).build().await?;
        Ok(Self {
            core,
            path: Some(path),
        })
    }

    pub async fn memory() -> Result<Self> {
        let storage = Storage::new_memory()
            .await
            .map_err(|e| Error::InvalidInput(format!("Hypercore storage: {e}")))?;
        Ok(Self {
            core: HypercoreBuilder::new(storage).build().await?,
            path: None,
        })
    }

    pub fn key(&self) -> [u8; 32] {
        *self.core.key()
    }

    pub fn discovery_key(&self) -> [u8; 32] {
        use blake2::digest::{KeyInit, Mac, consts::U32};
        type Blake2bMac256 = blake2::Blake2bMac<U32>;
        let key = self.key();
        let mut mac = <Blake2bMac256 as KeyInit>::new_from_slice(&key)
            .expect("32-byte Hypercore key is a valid Blake2b MAC key");
        mac.update(b"hypercore");
        mac.finalize().into_bytes().into()
    }

    pub fn len(&self) -> u64 {
        self.core.info().length
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub async fn append(&mut self, block: &[u8]) -> Result<u64> {
        Ok(self.core.append(block).await?.length)
    }

    pub async fn get(&mut self, index: u64) -> Result<Option<Vec<u8>>> {
        Ok(self.core.get(index).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn memory_log_appends_binary_blocks() {
        let mut log = CoreLog::memory().await.unwrap();
        let key = log.key();
        assert_eq!(log.append(&[0, 255, 3]).await.unwrap(), 1);
        assert_eq!(log.get(0).await.unwrap(), Some(vec![0, 255, 3]));
        assert_eq!(log.key(), key);
    }

    #[tokio::test]
    async fn disk_log_reopens_with_same_key_and_data() {
        let temp = tempfile::tempdir().unwrap();
        let key;
        {
            let mut log = CoreLog::create(temp.path()).await.unwrap();
            key = log.key();
            log.append(b"persisted").await.unwrap();
        }
        let mut reopened = CoreLog::create(temp.path()).await.unwrap();
        assert_eq!(reopened.key(), key);
        assert_eq!(reopened.get(0).await.unwrap(), Some(b"persisted".to_vec()));
    }
}
