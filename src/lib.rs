//! Rust implementation of the Hyperdrive metadata and Hyperblobs layout.
//!
//! Files are indexed in a JavaScript-compatible Hyperbee `files` sub-database.
//! Content is stored in a second Hypercore using Hyperblobs' 64 KiB blocks.

#![forbid(unsafe_code)]

mod crypto;
mod error;
mod path;
mod types;

pub use crypto::discovery_key;
pub use error::{Error, Result};
pub use types::{BlobId, Entry, FileValue, ListOptions, PutOptions};

use futures_lite::StreamExt;
use hyperbee::prefixed::PrefixedConfig;
use hyperbee::traverse::TraverseConfig;
use hyperbee::{Hyperbee, Metadata};
use hypercore::{Hypercore, HypercoreBuilder, Storage};
use std::path::{Path, PathBuf};
use tokio::sync::Mutex;

pub const BLOB_BLOCK_SIZE: usize = 64 * 1024;
const FILES_PREFIX: &[u8] = b"files";

/// A writable Hyperdrive backed by a metadata Hyperbee and content Hypercore.
pub struct Hyperdrive {
    db: Hyperbee,
    content: Mutex<Hypercore>,
    key: [u8; 32],
    content_key: [u8; 32],
    base_path: Option<PathBuf>,
}

impl Hyperdrive {
    pub async fn create(path: impl AsRef<Path>) -> Result<Self> {
        let base = path.as_ref().to_path_buf();
        tokio::fs::create_dir_all(&base).await?;
        let content_path = base.join("content");
        let db_path = base.join("db");

        let content = open_core(&content_path).await?;
        let content_key = content.key_pair().public.to_bytes();
        let metadata_core = open_core(&db_path).await?;
        let key = metadata_core.key_pair().public.to_bytes();
        let db = Hyperbee::from_hypercore(metadata_core)?;
        if db.version().await == 0 {
            db.create_header(Some(Metadata {
                content_feed: Some(content_key.to_vec()),
                user_data: None,
            }))
            .await?;
        }
        Ok(Self {
            db,
            content: Mutex::new(content),
            key,
            content_key,
            base_path: Some(base),
        })
    }

    pub async fn memory() -> Result<Self> {
        let content = HypercoreBuilder::new(Storage::new_memory().await?)
            .build()
            .await?;
        let content_key = content.key_pair().public.to_bytes();
        let metadata_core = HypercoreBuilder::new(Storage::new_memory().await?)
            .build()
            .await?;
        let key = metadata_core.key_pair().public.to_bytes();
        let db = Hyperbee::from_hypercore(metadata_core)?;
        db.create_header(Some(Metadata {
            content_feed: Some(content_key.to_vec()),
            user_data: None,
        }))
        .await?;
        Ok(Self {
            db,
            content: Mutex::new(content),
            key,
            content_key,
            base_path: None,
        })
    }

    pub fn key(&self) -> [u8; 32] {
        self.key
    }

    pub fn content_key(&self) -> [u8; 32] {
        self.content_key
    }

    pub fn discovery_key(&self) -> [u8; 32] {
        discovery_key(&self.key)
    }

    pub fn path(&self) -> Option<&Path> {
        self.base_path.as_deref()
    }

    pub async fn version(&self) -> u64 {
        self.db.version().await
    }

    pub async fn put(&self, name: &str, bytes: &[u8], options: PutOptions) -> Result<Entry> {
        let name = path::normalize(name, false)?;
        let blob = self.put_blob(bytes).await?;
        let value = FileValue::file(blob, options.executable, options.metadata);
        let encoded = serde_json::to_vec(&value)?;
        let (_, seq) = self.files().put(name.as_bytes(), Some(&encoded)).await?;
        Ok(Entry {
            seq,
            key: name,
            value,
        })
    }

    pub async fn put_entry(&self, name: &str, value: FileValue) -> Result<Entry> {
        let name = path::normalize(name, false)?;
        let encoded = serde_json::to_vec(&value)?;
        let (_, seq) = self.files().put(name.as_bytes(), Some(&encoded)).await?;
        Ok(Entry {
            seq,
            key: name,
            value,
        })
    }

    pub async fn get(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let Some(entry) = self.entry(name, false).await? else {
            return Ok(None);
        };
        let Some(blob) = entry.value.blob else {
            return Ok(None);
        };
        self.get_blob(&blob).await.map(Some)
    }

    /// Reads an inclusive byte range, matching Hyperdrive's `start`/`end` API.
    pub async fn get_range(
        &self,
        name: &str,
        start: u64,
        end_inclusive: Option<u64>,
    ) -> Result<Option<Vec<u8>>> {
        let Some(bytes) = self.get(name).await? else {
            return Ok(None);
        };
        let start = usize::try_from(start)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        let end = end_inclusive
            .and_then(|end| usize::try_from(end).ok())
            .map_or(bytes.len(), |end| end.saturating_add(1).min(bytes.len()));
        if start >= end {
            return Ok(Some(Vec::new()));
        }
        Ok(Some(bytes[start..end].to_vec()))
    }

    pub async fn entry(&self, name: &str, follow: bool) -> Result<Option<Entry>> {
        let mut name = path::normalize(name, false)?;
        for depth in 0..=16 {
            let Some((seq, Some(value))) = self.files().get(name.as_bytes()).await? else {
                return Ok(None);
            };
            let value: FileValue = serde_json::from_slice(&value)?;
            if !follow || value.linkname.is_none() {
                return Ok(Some(Entry {
                    seq,
                    key: name,
                    value,
                }));
            }
            if depth == 16 {
                return Err(Error::SymlinkLoop);
            }
            name = path::resolve(&name, value.linkname.as_deref().unwrap())?;
        }
        Err(Error::SymlinkLoop)
    }

    pub async fn exists(&self, name: &str) -> Result<bool> {
        Ok(self.entry(name, false).await?.is_some())
    }

    pub async fn delete(&self, name: &str) -> Result<bool> {
        let name = path::normalize(name, false)?;
        Ok(self.files().del(name.as_bytes()).await?.is_some())
    }

    pub async fn symlink(
        &self,
        name: &str,
        target: &str,
        metadata: Option<serde_json::Value>,
    ) -> Result<Entry> {
        self.put_entry(name, FileValue::symlink(target.to_string(), metadata))
            .await
    }

    pub async fn list(&self, folder: &str, options: ListOptions) -> Result<Vec<Entry>> {
        let folder = path::normalize(folder, true)?;
        let prefix = if folder == "/" {
            "/".to_string()
        } else {
            format!("{folder}/")
        };
        let mut stream = self.files().traverse(&TraverseConfig::default()).await?;
        let mut entries = Vec::new();
        while let Some(item) = stream.next().await {
            let item = item?;
            let key = String::from_utf8(item.key).map_err(|e| Error::InvalidPath(e.to_string()))?;
            if !key.starts_with(&prefix) {
                continue;
            }
            if !options.recursive && key[prefix.len()..].contains('/') {
                continue;
            }
            let Some(value) = item.value else {
                continue;
            };
            entries.push(Entry {
                seq: item.seq,
                key,
                value: serde_json::from_slice(&value)?,
            });
        }
        Ok(entries)
    }

    pub async fn readdir(&self, folder: &str) -> Result<Vec<String>> {
        let folder = path::normalize(folder, true)?;
        let prefix = if folder == "/" {
            "/".to_string()
        } else {
            format!("{folder}/")
        };
        let mut names = std::collections::BTreeSet::new();
        for entry in self
            .list(folder.as_str(), ListOptions { recursive: true })
            .await?
        {
            if let Some(name) = entry.key[prefix.len()..].split('/').next() {
                names.insert(name.to_string());
            }
        }
        Ok(names.into_iter().collect())
    }

    pub async fn clear(&self, name: &str) -> Result<bool> {
        let Some(entry) = self.entry(name, false).await? else {
            return Ok(false);
        };
        let Some(blob) = entry.value.blob else {
            return Ok(false);
        };
        self.content
            .lock()
            .await
            .clear(blob.block_offset, blob.block_offset + blob.block_length)
            .await?;
        Ok(true)
    }

    async fn put_blob(&self, bytes: &[u8]) -> Result<BlobId> {
        let mut content = self.content.lock().await;
        let info = content.info();
        let id = BlobId {
            block_offset: info.length,
            block_length: bytes.chunks(BLOB_BLOCK_SIZE).len() as u64,
            byte_offset: info.byte_length,
            byte_length: bytes.len() as u64,
        };
        if !bytes.is_empty() {
            let blocks: Vec<&[u8]> = bytes.chunks(BLOB_BLOCK_SIZE).collect();
            content.append_batch(&blocks).await?;
        }
        Ok(id)
    }

    async fn get_blob(&self, id: &BlobId) -> Result<Vec<u8>> {
        let mut content = self.content.lock().await;
        let mut output = Vec::with_capacity(id.byte_length as usize);
        for index in id.block_offset..id.block_offset + id.block_length {
            let block = content.get(index).await?.ok_or(Error::BlockNotAvailable)?;
            output.extend_from_slice(&block);
        }
        output.truncate(id.byte_length as usize);
        Ok(output)
    }

    fn files(&self) -> hyperbee::prefixed::Prefixed {
        self.db.sub(FILES_PREFIX, PrefixedConfig::default())
    }
}

async fn open_core(path: &Path) -> Result<Hypercore> {
    tokio::fs::create_dir_all(path).await?;
    let storage = Storage::new_disk(&path.to_path_buf(), false).await?;
    Ok(HypercoreBuilder::new(storage).build().await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn put_get_and_metadata_round_trip() {
        let drive = Hyperdrive::memory().await.unwrap();
        let entry = drive
            .put(
                "docs/readme.txt",
                b"hello",
                PutOptions {
                    executable: true,
                    metadata: Some(json!({"mime": "text/plain"})),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            drive.get("/docs/readme.txt").await.unwrap().unwrap(),
            b"hello"
        );
        assert!(entry.value.executable);
        assert_eq!(entry.value.metadata, Some(json!({"mime": "text/plain"})));
        assert!(drive.exists("/docs/readme.txt").await.unwrap());
    }

    #[tokio::test]
    async fn hyperblobs_uses_64k_blocks_and_exact_offsets() {
        let drive = Hyperdrive::memory().await.unwrap();
        let first = drive
            .put(
                "/first",
                &vec![1; BLOB_BLOCK_SIZE + 1],
                PutOptions::default(),
            )
            .await
            .unwrap();
        let second = drive
            .put("/second", b"abc", PutOptions::default())
            .await
            .unwrap();
        assert_eq!(
            first.value.blob,
            Some(BlobId {
                block_offset: 0,
                block_length: 2,
                byte_offset: 0,
                byte_length: BLOB_BLOCK_SIZE as u64 + 1,
            })
        );
        assert_eq!(
            second.value.blob,
            Some(BlobId {
                block_offset: 2,
                block_length: 1,
                byte_offset: BLOB_BLOCK_SIZE as u64 + 1,
                byte_length: 3,
            })
        );
    }

    #[tokio::test]
    async fn empty_files_are_valid_zero_block_blobs() {
        let drive = Hyperdrive::memory().await.unwrap();
        let entry = drive
            .put("/empty", b"", PutOptions::default())
            .await
            .unwrap();
        assert_eq!(entry.value.blob.as_ref().unwrap().block_length, 0);
        assert_eq!(drive.get("/empty").await.unwrap(), Some(Vec::new()));
    }

    #[tokio::test]
    async fn overwrite_updates_metadata_without_reusing_old_blob() {
        let drive = Hyperdrive::memory().await.unwrap();
        let old = drive
            .put("/x", b"old", PutOptions::default())
            .await
            .unwrap();
        let new = drive
            .put("/x", b"new", PutOptions::default())
            .await
            .unwrap();
        assert!(new.seq > old.seq);
        assert!(new.value.blob.unwrap().block_offset > old.value.blob.unwrap().block_offset);
        assert_eq!(drive.get("/x").await.unwrap().unwrap(), b"new");
    }

    #[tokio::test]
    async fn deletion_removes_entry_but_not_other_files() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive.put("/a", b"a", PutOptions::default()).await.unwrap();
        drive.put("/b", b"b", PutOptions::default()).await.unwrap();
        assert!(drive.delete("/a").await.unwrap());
        assert!(!drive.delete("/a").await.unwrap());
        assert_eq!(drive.get("/a").await.unwrap(), None);
        assert_eq!(drive.get("/b").await.unwrap().unwrap(), b"b");
    }

    #[tokio::test]
    async fn follows_relative_and_absolute_symlinks() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive
            .put("/target", b"data", PutOptions::default())
            .await
            .unwrap();
        drive
            .symlink("/dir/relative", "../target", None)
            .await
            .unwrap();
        drive.symlink("/absolute", "/target", None).await.unwrap();
        assert_eq!(
            drive
                .entry("/dir/relative", true)
                .await
                .unwrap()
                .unwrap()
                .key,
            "/target"
        );
        assert_eq!(
            drive.entry("/absolute", true).await.unwrap().unwrap().key,
            "/target"
        );
        assert_eq!(drive.get("/absolute").await.unwrap(), None);
    }

    #[tokio::test]
    async fn detects_symlink_cycles() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive.symlink("/a", "/b", None).await.unwrap();
        drive.symlink("/b", "/a", None).await.unwrap();
        assert!(matches!(
            drive.entry("/a", true).await,
            Err(Error::SymlinkLoop)
        ));
    }

    #[tokio::test]
    async fn list_supports_shallow_and_recursive_modes() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive.put("/a", b"a", PutOptions::default()).await.unwrap();
        drive
            .put("/dir/b", b"b", PutOptions::default())
            .await
            .unwrap();
        drive
            .put("/dir/nested/c", b"c", PutOptions::default())
            .await
            .unwrap();
        let shallow = drive
            .list("/dir", ListOptions { recursive: false })
            .await
            .unwrap();
        assert_eq!(
            shallow
                .iter()
                .map(|entry| entry.key.as_str())
                .collect::<Vec<_>>(),
            ["/dir/b"]
        );
        let recursive = drive
            .list("/dir", ListOptions { recursive: true })
            .await
            .unwrap();
        assert_eq!(recursive.len(), 2);
        assert_eq!(drive.readdir("/").await.unwrap(), ["a", "dir"]);
    }

    #[tokio::test]
    async fn clear_reclaims_blocks_but_preserves_metadata() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive
            .put("/x", b"data", PutOptions::default())
            .await
            .unwrap();
        assert!(drive.clear("/x").await.unwrap());
        assert!(drive.exists("/x").await.unwrap());
        assert!(matches!(
            drive.get("/x").await,
            Err(Error::BlockNotAvailable)
        ));
    }

    #[tokio::test]
    async fn inclusive_range_reads_cross_blob_blocks() {
        let drive = Hyperdrive::memory().await.unwrap();
        let mut bytes = vec![b'a'; BLOB_BLOCK_SIZE];
        bytes.extend_from_slice(b"bcdef");
        drive
            .put("/x", &bytes, PutOptions::default())
            .await
            .unwrap();
        assert_eq!(
            drive
                .get_range(
                    "/x",
                    BLOB_BLOCK_SIZE as u64 - 1,
                    Some(BLOB_BLOCK_SIZE as u64 + 2)
                )
                .await
                .unwrap()
                .unwrap(),
            b"abcd"
        );
    }

    #[tokio::test]
    async fn disk_drive_reopens_with_same_keys_and_data() {
        let temp = tempfile::tempdir().unwrap();
        let (key, content_key);
        {
            let drive = Hyperdrive::create(temp.path()).await.unwrap();
            drive
                .put("/persisted", b"yes", PutOptions::default())
                .await
                .unwrap();
            key = drive.key();
            content_key = drive.content_key();
        }
        let drive = Hyperdrive::create(temp.path()).await.unwrap();
        assert_eq!(drive.key(), key);
        assert_eq!(drive.content_key(), content_key);
        assert_eq!(drive.get("/persisted").await.unwrap().unwrap(), b"yes");
    }

    #[test]
    fn file_value_json_matches_javascript_shape() {
        let value = FileValue::file(
            BlobId {
                block_offset: 1,
                block_length: 2,
                byte_offset: 3,
                byte_length: 4,
            },
            false,
            None,
        );
        assert_eq!(
            String::from_utf8(serde_json::to_vec(&value).unwrap()).unwrap(),
            r#"{"executable":false,"linkname":null,"blob":{"blockOffset":1,"blockLength":2,"byteOffset":3,"byteLength":4},"metadata":null}"#
        );
    }

    #[test]
    fn files_sub_database_prefix_matches_sub_encoder() {
        let key = [FILES_PREFIX, b"\0", b"/file"].concat();
        assert_eq!(key, b"files\0/file");
    }
}
