//! Rust implementation of the Hyperdrive metadata and Hyperblobs data model.
//!
//! Files are indexed in the same Hyperbee `files\0` sub-database used by
//! JavaScript Hyperdrive, and content uses Hyperblobs-compatible identifiers
//! and 64 KiB blocks. See `COMPATIBILITY.md` for the Hypercore-v11 boundary.

#![forbid(unsafe_code)]

mod crypto;
mod error;
mod path;
mod types;

pub use crypto::{content_manifest, discovery_key};
pub use error::{Error, Result};
pub use types::{BlobId, Entry, FileValue, ListOptions, PutOptions};

use futures_lite::StreamExt;
use hyperbee::prefixed::PrefixedConfig;
use hyperbee::traverse::{InfiniteKeys, LimitValue, TraverseConfig};
use hyperbee::{Hyperbee, Metadata};
#[cfg(feature = "corestore")]
use hypercore::CorestoreHandle;
use hypercore::replication::protomux::Frame;
use hypercore::replication::{ReadOptions, SharedCore};
use hypercore::{Hypercore, HypercoreBuilder, Manifest, Storage};
use peeroxide::SwarmConnection;
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub const BLOB_BLOCK_SIZE: usize = 64 * 1024;
const FILES_PREFIX: &[u8] = b"files";

/// A writable Hyperdrive backed by a metadata Hyperbee and content Hypercore.
pub struct Hyperdrive {
    db: Hyperbee,
    metadata: SharedCore,
    content: SharedCore,
    key: [u8; 32],
    content_key: [u8; 32],
    base_path: Option<PathBuf>,
}

impl Hyperdrive {
    /// Normalize a path using the same rules as JavaScript `Hyperdrive.normalizePath`.
    pub fn normalize_path(name: &str) -> Result<String> {
        path::normalize(name, false)
    }

    /// Create or reopen a modern, manifest-keyed Hyperdrive.
    pub async fn create(path: impl AsRef<Path>) -> Result<Self> {
        let base = path.as_ref().to_path_buf();
        tokio::fs::create_dir_all(&base).await?;
        let content_path = base.join("content");
        let db_path = base.join("db");

        let metadata_core = open_core(&db_path).await?;
        let is_new = metadata_core.info().length == 0;
        let key = *metadata_core.key();
        let manifest = metadata_core
            .manifest()
            .cloned()
            .ok_or_else(|| Error::Incompatible(base.clone()))?;
        let key_pair = metadata_core.key_pair().cloned();
        let blobs_manifest =
            content_manifest(&manifest, &key).ok_or_else(|| Error::Incompatible(base.clone()))?;
        let content_core = open_manifest_core(&content_path, blobs_manifest, key_pair).await?;
        let content_key = *content_core.key();
        let metadata = SharedCore::from_hypercore(metadata_core);
        let content = SharedCore::from_hypercore(content_core);
        let db = Hyperbee::from_hypercore(metadata.clone())?;
        if is_new {
            db.create_header(Some(Metadata {
                content_feed: None,
                user_data: None,
            }))
            .await?;
        }
        Ok(Self {
            db,
            metadata,
            content,
            key,
            content_key,
            base_path: Some(base),
        })
    }

    /// Create an in-memory modern, manifest-keyed drive.
    pub async fn memory() -> Result<Self> {
        let metadata_core = HypercoreBuilder::new(Storage::new_memory().await?)
            .build()
            .await?;
        let key = *metadata_core.key();
        let manifest = metadata_core
            .manifest()
            .cloned()
            .ok_or_else(|| Error::Replication("new metadata core has no manifest".into()))?;
        let key_pair = metadata_core.key_pair().cloned();
        let blobs_manifest = content_manifest(&manifest, &key)
            .ok_or_else(|| Error::Replication("new metadata core has no content manifest".into()))?;
        let content_core = HypercoreBuilder::new(Storage::new_memory().await?)
            .manifest(blobs_manifest)
            .key_pair(key_pair.ok_or_else(|| {
                Error::Replication("new writable metadata core has no key pair".into())
            })?)
            .build()
            .await?;
        let content_key = *content_core.key();
        let metadata = SharedCore::from_hypercore(metadata_core);
        let content = SharedCore::from_hypercore(content_core);
        let db = Hyperbee::from_hypercore(metadata.clone())?;
        db.create_header(Some(Metadata {
            content_feed: None,
            user_data: None,
        }))
        .await?;
        Ok(Self {
            db,
            metadata,
            content,
            key,
            content_key,
            base_path: None,
        })
    }

    /// Open a JavaScript Corestore-backed Hyperdrive by its metadata key.
    ///
    /// The Corestore must not be open concurrently in another process. Both
    /// cores are resolved from their Hypercore discovery keys and use the same
    /// RocksDB schema as `corestore@7` / `hypercore-storage@3`.
    #[cfg(feature = "corestore")]
    pub async fn open_corestore(path: impl AsRef<Path>, key: [u8; 32]) -> Result<Self> {
        let base = path.as_ref().to_path_buf();
        let store = CorestoreHandle::open(&base)?;
        let metadata_storage = Storage::new_corestore(&store, Some(discovery_key(&key))).await?;
        let metadata_core = HypercoreBuilder::new(metadata_storage)
            .key(key)
            .build()
            .await?;
        let manifest = metadata_core
            .manifest()
            .cloned()
            .ok_or_else(|| Error::Incompatible(base.clone()))?;
        let key_pair = metadata_core.key_pair().cloned();
        let blobs_manifest =
            content_manifest(&manifest, &key).ok_or_else(|| Error::Incompatible(base.clone()))?;
        let content_key = hypercore::hypercore_key(&blobs_manifest, false)?;
        let content_storage =
            Storage::new_corestore(&store, Some(discovery_key(&content_key))).await?;
        let mut builder = HypercoreBuilder::new(content_storage)
            .key(content_key)
            .manifest(blobs_manifest);
        if let Some(key_pair) = key_pair {
            builder = builder.key_pair(key_pair);
        }
        let content_core = builder.build().await?;
        let metadata = SharedCore::from_hypercore(metadata_core);
        let content = SharedCore::from_hypercore(content_core);
        let db = Hyperbee::from_hypercore(metadata.clone())?;
        Ok(Self {
            db,
            metadata,
            content,
            key,
            content_key,
            base_path: Some(base),
        })
    }

    /// Assemble a drive from already-open metadata and content cores.
    ///
    /// This is useful for remote bootstrap: replicate the metadata core by key,
    /// derive and open the content core after its manifest arrives, then attach
    /// both cores here. The content identity is checked before the drive is
    /// exposed.
    pub async fn from_cores(metadata: SharedCore, content: SharedCore) -> Result<Self> {
        let key = metadata.key().await?;
        let manifest = metadata
            .manifest()
            .await?
            .ok_or_else(|| Error::Replication("metadata manifest is not available".into()))?;
        let blobs_manifest = content_manifest(&manifest, &key)
            .ok_or_else(|| Error::Replication("metadata core is compat/legacy".into()))?;
        let expected_content_key = hypercore::hypercore_key(&blobs_manifest, false)?;
        let content_key = content.key().await?;
        if content_key != expected_content_key {
            return Err(Error::Replication(
                "content core does not match the metadata manifest".into(),
            ));
        }
        let db = Hyperbee::from_hypercore(metadata.clone())?;
        Ok(Self {
            db,
            metadata,
            content,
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

    /// The metadata Hypercore used by Hyperbee and replication.
    pub fn metadata_core(&self) -> &SharedCore {
        &self.metadata
    }

    /// The Hyperblobs content Hypercore used by replication.
    pub fn content_core(&self) -> &SharedCore {
        &self.content
    }

    /// Replicate both Hyperdrive cores over one Peeroxide/Hyperswarm connection.
    pub async fn replicate(
        &self,
        mut connection: SwarmConnection,
    ) -> Result<tokio::task::JoinHandle<Result<()>>> {
        let handshake_hash = *connection.peer.stream.handshake_hash();
        let (metadata, metadata_open) = self
            .metadata
            .create_protocol_channel(1, connection.is_initiator, handshake_hash)
            .await?;
        let (content, content_open) = self
            .content
            .create_protocol_channel(2, connection.is_initiator, handshake_hash)
            .await?;
        connection
            .peer
            .stream
            .write(&metadata_open)
            .await
            .map_err(|error| Error::Replication(error.to_string()))?;
        connection
            .peer
            .stream
            .write(&content_open)
            .await
            .map_err(|error| Error::Replication(error.to_string()))?;

        let metadata_key = self.discovery_key();
        let content_key = discovery_key(&self.content_key);
        Ok(tokio::spawn(async move {
            loop {
                for packet in metadata.drain()? {
                    connection
                        .peer
                        .stream
                        .write(&packet)
                        .await
                        .map_err(|error| Error::Replication(error.to_string()))?;
                }
                for packet in content.drain()? {
                    connection
                        .peer
                        .stream
                        .write(&packet)
                        .await
                        .map_err(|error| Error::Replication(error.to_string()))?;
                }

                match tokio::time::timeout(
                    std::time::Duration::from_millis(20),
                    connection.peer.stream.read(),
                )
                .await
                {
                    Ok(Ok(Some(packet))) => {
                        let frames = Frame::decode(&packet)
                            .map_err(|error| Error::Replication(error.to_string()))?;
                        let metadata_packet = frames.iter().any(|frame| match frame {
                            Frame::Open { id, .. } => {
                                id.as_deref() == Some(metadata_key.as_slice())
                            }
                            Frame::Message { channel_id, .. }
                            | Frame::Reject { channel_id }
                            | Frame::Close { channel_id } => *channel_id == metadata.channel_id(),
                        });
                        let content_packet = frames.iter().any(|frame| match frame {
                            Frame::Open { id, .. } => id.as_deref() == Some(content_key.as_slice()),
                            Frame::Message { channel_id, .. }
                            | Frame::Reject { channel_id }
                            | Frame::Close { channel_id } => *channel_id == content.channel_id(),
                        });
                        if metadata_packet {
                            metadata.receive(&packet).await?;
                        }
                        if content_packet {
                            content.receive(&packet).await?;
                        }
                    }
                    Ok(Ok(None)) => break,
                    Ok(Err(error)) => return Err(Error::Replication(error.to_string())),
                    Err(_) => {}
                }
            }
            Ok(())
        }))
    }

    pub fn discovery_key(&self) -> [u8; 32] {
        discovery_key(&self.key)
    }

    pub fn path(&self) -> Option<&Path> {
        self.base_path.as_deref()
    }

    /// Release decoded Hyperbee blocks retained only to accelerate metadata reads.
    ///
    /// Hyperdrive handles may remain open for reuse; this trims their inactive
    /// metadata working set without closing either underlying Hypercore.
    pub async fn clear_read_cache(&self) {
        self.db.clear_read_cache().await;
    }

    pub async fn version(&self) -> Result<u64> {
        Ok(self.db.version().await?)
    }

    pub async fn put(&self, name: &str, bytes: &[u8], options: PutOptions) -> Result<Entry> {
        // JavaScript Hyperdrive writes the blob before normalizing/validating the
        // metadata path. Preserve that ordering, including orphaned blob blocks
        // when an invalid filename makes the metadata write fail.
        let blob = self.put_blob(bytes).await?;
        let name = path::normalize(name, false)?;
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
        self.get_limited(name, usize::MAX).await
    }

    /// Read a file while refusing to materialize more than `max_bytes`.
    ///
    /// The limit is checked against ordinary blob metadata before any content
    /// blocks are read. Block-map blobs validate their mapped logical length
    /// before allocating the output buffer.
    pub async fn get_limited(&self, name: &str, max_bytes: usize) -> Result<Option<Vec<u8>>> {
        let Some(entry) = self.entry(name, false).await? else {
            return Ok(None);
        };
        let Some(blob) = entry.value.blob else {
            return Ok(None);
        };
        self.get_blob_limited(&blob, max_bytes).await.map(Some)
    }

    /// Reads an inclusive byte range, matching Hyperdrive's `start`/`end` API.
    ///
    /// Only content blocks intersecting the requested logical range are read.
    pub async fn get_range(
        &self,
        name: &str,
        start: u64,
        end_inclusive: Option<u64>,
    ) -> Result<Option<Vec<u8>>> {
        let Some(entry) = self.entry(name, false).await? else {
            return Ok(None);
        };
        let Some(blob) = entry.value.blob else {
            return Ok(None);
        };
        self.get_blob_range(&blob, start, end_inclusive).await.map(Some)
    }

    pub async fn entry(&self, name: &str, follow: bool) -> Result<Option<Entry>> {
        if !follow {
            let name = path::normalize(name, false)?;
            return self.entry_normalized(&name).await;
        }

        // Keep the fetch at the top of the loop, exactly like JavaScript
        // Hyperdrive. In particular, after resolving the 16th symlink target
        // JavaScript throws without fetching/validating a 17th node.
        let mut name = name.to_string();
        for _ in 0..16 {
            let normalized = path::normalize(&name, false)?;
            let Some(entry) = self.entry_normalized(&normalized).await? else {
                return Ok(None);
            };
            let Some(linkname) = entry.value.linkname.as_deref() else {
                return Ok(Some(entry));
            };
            name = path::resolve(&entry.key, linkname)?;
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
        if options.recursive {
            return self.entries_under_matching(&folder, None, None).await;
        }

        // Reproduce `shallowReadStream`'s `peek(prefixRange(folder, prev))`
        // cursor exactly. Stream descendants instead of materializing every
        // recursive entry first; only the shallow result set remains resident.
        Ok(self
            .shallow_entries_under(&folder)
            .await?
            .into_iter()
            .map(|(_, entry)| entry)
            .collect())
    }

    /// Recursively list at most `max_entries` live paths below a folder without
    /// decoding file metadata values.
    pub async fn paths_recursive_limited(
        &self,
        folder: &str,
        max_entries: usize,
    ) -> Result<Vec<String>> {
        self.paths_recursive_limited_bytes(folder, max_entries, usize::MAX)
            .await
    }

    /// Recursively list live paths with both entry-count and cumulative UTF-8 byte budgets.
    pub async fn paths_recursive_limited_bytes(
        &self,
        folder: &str,
        max_entries: usize,
        max_path_bytes: usize,
    ) -> Result<Vec<String>> {
        let folder = path::normalize(folder, true)?;
        self.paths_under_matching(&folder, None, max_entries, max_path_bytes)
            .await
    }

    /// Validate recursive path count/bytes without retaining the path set.
    pub async fn validate_paths_recursive_limits(
        &self,
        folder: &str,
        max_entries: usize,
        max_path_bytes: usize,
    ) -> Result<usize> {
        let folder = path::normalize(folder, true)?;
        self.validate_paths_under_limits(&folder, max_entries, max_path_bytes)
            .await
    }

    /// Return one lexicographically ordered page of live recursive paths after
    /// `after`, retaining at most `max_entries` and `max_path_bytes`.
    pub async fn paths_recursive_page_limited_bytes(
        &self,
        folder: &str,
        after: Option<&str>,
        max_entries: usize,
        max_path_bytes: usize,
    ) -> Result<Vec<String>> {
        let folder = path::normalize(folder, true)?;
        self.paths_under_page(&folder, after, max_entries, max_path_bytes)
            .await
    }

    /// Recursively list at most `max_entries` live paths matching a full-key prefix
    /// without decoding file metadata values.
    pub async fn paths_prefix_limited(
        &self,
        folder: &str,
        key_prefix: &str,
        max_entries: usize,
    ) -> Result<Vec<String>> {
        self.paths_prefix_limited_bytes(folder, key_prefix, max_entries, usize::MAX)
            .await
    }

    /// Prefix-filtered path listing with both entry-count and cumulative byte budgets.
    pub async fn paths_prefix_limited_bytes(
        &self,
        folder: &str,
        key_prefix: &str,
        max_entries: usize,
        max_path_bytes: usize,
    ) -> Result<Vec<String>> {
        let folder = path::normalize(folder, true)?;
        self.paths_under_matching(&folder, Some(key_prefix), max_entries, max_path_bytes)
            .await
    }

    pub async fn readdir(&self, folder: &str) -> Result<Vec<String>> {
        let folder = path::normalize(folder, true)?;
        self.shallow_names_under(&folder).await
    }

    pub async fn clear(&self, name: &str) -> Result<bool> {
        let Some(entry) = self.entry(name, false).await? else {
            return Ok(false);
        };
        let Some(blob) = entry.value.blob else {
            return Ok(false);
        };
        validate_blob_id(&blob)?;
        if blob.is_block_map() && validate_block_map_available(&self.content, &blob).await? {
            clear_block_map_entries(&self.content, &blob).await?;
        }
        let end = blob.block_offset.checked_add(blob.block_length).ok_or_else(|| {
            Error::InvalidBlockMap("blob block range overflows u64".into())
        })?;
        self.content.clear(blob.block_offset, end).await?;
        Ok(true)
    }

    /// Compare two entries using the same sequence ordering as `drive.compare`.
    pub fn compare(a: &Entry, b: &Entry) -> i8 {
        match a.seq.cmp(&b.seq) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        }
    }

    /// Return the content-core length required by the current metadata tree.
    pub async fn get_blobs_length(&self) -> Result<u64> {
        let mut length = 0;
        if self.db.version().await? <= 1 {
            return Ok(0);
        }
        // JS scans the root Hyperbee, not only the `files` sub-database. Values
        // without a `blob` property are ignored.
        let mut stream = self.db.traverse(TraverseConfig::default()).await?;
        while let Some(item) = stream.next().await {
            let item = item?;
            let Some(value) = item.value else { continue };
            #[derive(Deserialize)]
            struct BlobValue {
                #[serde(default)]
                blob: Option<BlobId>,
            }
            let BlobValue { blob: Some(blob) } = serde_json::from_slice(&value)? else {
                continue;
            };
            validate_blob_id(&blob)?;
            let end = blob.block_offset.checked_add(blob.block_length).ok_or_else(|| {
                Error::InvalidBlockMap("blob block range overflows u64".into())
            })?;
            length = length.max(end);
        }
        Ok(length)
    }

    async fn put_blob(&self, bytes: &[u8]) -> Result<BlobId> {
        let info = self.content.info().await?;
        let id = BlobId {
            block_offset: info.length,
            block_length: bytes.chunks(BLOB_BLOCK_SIZE).len() as u64,
            byte_offset: u64::try_from(info.byte_length)
                .map_err(|_| Error::InvalidBlockMap("negative content byte length".into()))?,
            byte_length: bytes.len() as u64,
            block_map: None,
        };
        if !bytes.is_empty() {
            let blocks: Vec<&[u8]> = bytes.chunks(BLOB_BLOCK_SIZE).collect();
            self.content.append_batch(&blocks).await?;
        }
        Ok(id)
    }

    async fn get_blob(&self, id: &BlobId) -> Result<Vec<u8>> {
        self.get_blob_limited(id, usize::MAX).await
    }

    async fn get_blob_range(
        &self,
        id: &BlobId,
        start: u64,
        end_inclusive: Option<u64>,
    ) -> Result<Vec<u8>> {
        validate_blob_id(id)?;
        if id.is_block_map() {
            if id.block_length > 64 {
                return Err(Error::InvalidBlockMap("block map is too large".into()));
            }
            let requested_end = end_inclusive.map(|end| end.saturating_add(1));
            let eager_capacity = requested_end
                .map(|end| end.saturating_sub(start))
                .and_then(|length| usize::try_from(length).ok())
                .unwrap_or(BLOB_BLOCK_SIZE * 16)
                .min(BLOB_BLOCK_SIZE * 16);
            let mut output = Vec::with_capacity(eager_capacity);
            let mut logical_offset = 0u64;
            let mut entry_count = 0u64;
            let map_end = id.block_offset.checked_add(id.block_length).ok_or_else(|| {
                Error::InvalidBlockMap("block-map range overflows u64".into())
            })?;
            'map_blocks: for map_index in id.block_offset..map_end {
                let buffer = self
                    .content
                    .get_with_options(map_index, nowait())
                    .await?
                    .ok_or(Error::BlockNotAvailable)?;
                let mut cursor = 0usize;
                let count = decode_block_map_header(&buffer, &mut cursor)?;
                entry_count = entry_count.checked_add(count).ok_or_else(|| {
                    Error::InvalidBlockMap("combined block map count overflows u64".into())
                })?;
                if entry_count > 0x10_0000 {
                    return Err(Error::InvalidBlockMap(
                        "combined block map is too large".into(),
                    ));
                }
                for _ in 0..count {
                    if requested_end.is_some_and(|end| logical_offset >= end) {
                        break 'map_blocks;
                    }
                    let mapped_index = decode_compact_uint(&buffer, &mut cursor)?;
                    let byte_length = decode_compact_uint(&buffer, &mut cursor)?;
                    if byte_length > BLOB_BLOCK_SIZE as u64 {
                        return Err(Error::InvalidBlockMap(
                            "mapped block byteLength exceeds Hyperblobs block size".into(),
                        ));
                    }
                    let block_end = logical_offset.checked_add(byte_length).ok_or_else(|| {
                        Error::InvalidBlockMap("mapped blob byteLength overflows u64".into())
                    })?;
                    if block_end <= start {
                        logical_offset = block_end;
                        continue;
                    }
                    let block = self
                        .content
                        .get_with_options(mapped_index, nowait())
                        .await?
                        .ok_or(Error::BlockNotAvailable)?;
                    let declared = usize::try_from(byte_length).map_err(|_| {
                        Error::InvalidBlockMap("block byteLength overflows usize".into())
                    })?;
                    if block.len() < declared {
                        return Err(Error::InvalidBlockMap(
                            "mapped block is shorter than its byteLength".into(),
                        ));
                    }
                    let from = usize::try_from(start.saturating_sub(logical_offset)).map_err(|_| {
                        Error::InvalidBlockMap("range offset exceeds usize".into())
                    })?;
                    let effective_end = requested_end.unwrap_or(u64::MAX);
                    let to = usize::try_from((effective_end - logical_offset).min(byte_length))
                        .map_err(|_| Error::InvalidBlockMap("range offset exceeds usize".into()))?;
                    output.extend_from_slice(&block[from..to]);
                    logical_offset = block_end;
                }
            }
            return Ok(output);
        }

        let logical_length = id.byte_length;
        let end = end_inclusive
            .map(|end| end.saturating_add(1).min(logical_length))
            .unwrap_or(logical_length);
        let start = start.min(logical_length);
        if start >= end {
            return Ok(Vec::new());
        }
        let capacity = usize::try_from(end - start)
            .map_err(|_| Error::ResourceLimit("requested range exceeds usize".into()))?;
        let mut output = Vec::with_capacity(capacity.min(BLOB_BLOCK_SIZE * 16));
        let first_block = start / BLOB_BLOCK_SIZE as u64;
        let last_block = (end - 1) / BLOB_BLOCK_SIZE as u64;
        for block_number in first_block..=last_block {
            if block_number >= id.block_length {
                return Err(Error::InvalidBlockMap(
                    "blob block range is shorter than declared byteLength".into(),
                ));
            }
            let index = id.block_offset.checked_add(block_number).ok_or_else(|| {
                Error::InvalidBlockMap("blob block range overflows u64".into())
            })?;
            let block = self
                .content
                .get_with_options(index, nowait())
                .await?
                .ok_or(Error::BlockNotAvailable)?;
            let consumed = block_number
                .checked_mul(BLOB_BLOCK_SIZE as u64)
                .ok_or_else(|| Error::InvalidBlockMap("blob byte offset overflows u64".into()))?;
            let remaining = id.byte_length.checked_sub(consumed).ok_or_else(|| {
                Error::InvalidBlockMap("blob block range exceeds declared byteLength".into())
            })?;
            let expected_len = usize::try_from(remaining.min(BLOB_BLOCK_SIZE as u64))
                .map_err(|_| Error::InvalidBlockMap("blob block length exceeds usize".into()))?;
            if block.len() != expected_len {
                return Err(Error::InvalidBlockMap(format!(
                    "content block {index} contains {} bytes but {expected_len} were expected",
                    block.len()
                )));
            }
            let logical_offset = consumed;
            let from = usize::try_from(start.saturating_sub(logical_offset))
                .map_err(|_| Error::InvalidBlockMap("range offset exceeds usize".into()))?;
            let to = usize::try_from((end - logical_offset).min(block.len() as u64))
                .map_err(|_| Error::InvalidBlockMap("range offset exceeds usize".into()))?;
            output.extend_from_slice(&block[from..to]);
        }
        Ok(output)
    }

    async fn get_blob_limited(&self, id: &BlobId, max_bytes: usize) -> Result<Vec<u8>> {
        validate_blob_id(id)?;
        let max_bytes_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
        if !id.is_block_map() && id.byte_length > max_bytes_u64 {
            return Err(Error::ResourceLimit(format!(
                "blob byteLength {} exceeds {max_bytes} bytes",
                id.byte_length
            )));
        }
        if id.is_block_map() {
            if id.block_length > 64 {
                return Err(Error::InvalidBlockMap("block map is too large".into()));
            }
            let map_end = id.block_offset.checked_add(id.block_length).ok_or_else(|| {
                Error::InvalidBlockMap("block-map range overflows u64".into())
            })?;
            let mut mapped_length = 0u64;
            let mut entry_count = 0u64;
            for map_index in id.block_offset..map_end {
                let buffer = self
                    .content
                    .get_with_options(map_index, nowait())
                    .await?
                    .ok_or(Error::BlockNotAvailable)?;
                let mut cursor = 0usize;
                let count = decode_block_map_header(&buffer, &mut cursor)?;
                entry_count = entry_count.checked_add(count).ok_or_else(|| {
                    Error::InvalidBlockMap("combined block map count overflows u64".into())
                })?;
                if entry_count > 0x10_0000 {
                    return Err(Error::InvalidBlockMap(
                        "combined block map is too large".into(),
                    ));
                }
                for _ in 0..count {
                    let _index = decode_compact_uint(&buffer, &mut cursor)?;
                    let byte_length = decode_compact_uint(&buffer, &mut cursor)?;
                    if byte_length > BLOB_BLOCK_SIZE as u64 {
                        return Err(Error::InvalidBlockMap(
                            "mapped block byteLength exceeds Hyperblobs block size".into(),
                        ));
                    }
                    mapped_length = mapped_length.checked_add(byte_length).ok_or_else(|| {
                        Error::InvalidBlockMap("mapped blob byteLength overflows u64".into())
                    })?;
                    if mapped_length > max_bytes_u64 {
                        return Err(Error::ResourceLimit(format!(
                            "mapped blob length exceeds {max_bytes} bytes"
                        )));
                    }
                }
            }

            let capacity = usize::try_from(mapped_length).map_err(|_| {
                Error::InvalidBlockMap("logical blob length overflows usize".into())
            })?;
            let eager_capacity = BLOB_BLOCK_SIZE.checked_mul(16).unwrap_or(BLOB_BLOCK_SIZE);
            let mut output = Vec::with_capacity(capacity.min(eager_capacity));
            for map_index in id.block_offset..map_end {
                let buffer = self
                    .content
                    .get_with_options(map_index, nowait())
                    .await?
                    .ok_or(Error::BlockNotAvailable)?;
                let mut cursor = 0usize;
                let count = decode_block_map_header(&buffer, &mut cursor)?;
                for _ in 0..count {
                    let mapped_index = decode_compact_uint(&buffer, &mut cursor)?;
                    let byte_length = decode_compact_uint(&buffer, &mut cursor)?;
                    let block = self
                        .content
                        .get_with_options(mapped_index, nowait())
                        .await?
                        .ok_or(Error::BlockNotAvailable)?;
                    let length = usize::try_from(byte_length).map_err(|_| {
                        Error::InvalidBlockMap("block byteLength overflows usize".into())
                    })?;
                    if block.len() < length {
                        return Err(Error::InvalidBlockMap(
                            "mapped block is shorter than its byteLength".into(),
                        ));
                    }
                    output.extend_from_slice(&block[..length]);
                }
            }
            return Ok(output);
        }

        let capacity = usize::try_from(id.byte_length).unwrap_or(usize::MAX);
        let eager_capacity = BLOB_BLOCK_SIZE.checked_mul(16).unwrap_or(BLOB_BLOCK_SIZE);
        let mut output = Vec::with_capacity(capacity.min(eager_capacity));
        let end = id.block_offset.checked_add(id.block_length).ok_or_else(|| {
            Error::InvalidBlockMap("blob block range overflows u64".into())
        })?;
        for index in id.block_offset..end {
            let block = self
                .content
                .get_with_options(index, nowait())
                .await?
                .ok_or(Error::BlockNotAvailable)?;
            let block_number = index - id.block_offset;
            let consumed = block_number
                .checked_mul(BLOB_BLOCK_SIZE as u64)
                .ok_or_else(|| Error::InvalidBlockMap("blob byte offset overflows u64".into()))?;
            let remaining = id.byte_length.checked_sub(consumed).ok_or_else(|| {
                Error::InvalidBlockMap("blob block range exceeds declared byteLength".into())
            })?;
            let expected_len = usize::try_from(remaining.min(BLOB_BLOCK_SIZE as u64))
                .map_err(|_| Error::InvalidBlockMap("blob block length exceeds usize".into()))?;
            if block.len() != expected_len {
                return Err(Error::InvalidBlockMap(format!(
                    "content block {index} contains {} bytes but {expected_len} were expected",
                    block.len()
                )));
            }
            output.extend_from_slice(&block);
        }
        let expected = usize::try_from(id.byte_length)
            .map_err(|_| Error::InvalidBlockMap("blob byteLength overflows usize".into()))?;
        if output.len() != expected {
            return Err(Error::InvalidBlockMap(format!(
                "blob contains {} bytes but metadata declares {expected}",
                output.len()
            )));
        }
        Ok(output)
    }

    async fn entry_normalized(&self, name: &str) -> Result<Option<Entry>> {
        let Some((seq, Some(value))) = self.files().get(name.as_bytes()).await? else {
            return Ok(None);
        };
        Ok(Some(Entry {
            seq,
            key: name.to_string(),
            value: serde_json::from_slice(&value)?,
        }))
    }

    async fn validate_paths_under_limits(
        &self,
        folder: &str,
        max_entries: usize,
        max_path_bytes: usize,
    ) -> Result<usize> {
        let folder_prefix = format!("{folder}/");
        let max_value = lexicographic_prefix_end(folder_prefix.as_bytes())
            .map(LimitValue::Finite)
            .unwrap_or(LimitValue::Infinite(InfiniteKeys::Positive));
        let config = TraverseConfig {
            min_value: LimitValue::Finite(folder_prefix.as_bytes().to_vec()),
            min_inclusive: true,
            max_value,
            max_inclusive: false,
            reversed: false,
            limit: None,
        };
        let mut stream = self.files().traverse(&config).await?;
        let mut count = 0usize;
        let mut path_bytes = 0usize;
        while let Some(item) = stream.next().await {
            let item = item?;
            if item.value.is_none() {
                continue;
            }
            let key = std::str::from_utf8(&item.key)
                .map_err(|error| Error::InvalidPath(error.to_string()))?;
            if !key.starts_with(&folder_prefix) {
                continue;
            }
            if count >= max_entries {
                return Err(Error::ResourceLimit(format!(
                    "file list exceeds {max_entries} entries"
                )));
            }
            path_bytes = path_bytes.checked_add(key.len()).ok_or_else(|| {
                Error::ResourceLimit("file list path bytes overflow usize".into())
            })?;
            if path_bytes > max_path_bytes {
                return Err(Error::ResourceLimit(format!(
                    "file list paths exceed {max_path_bytes} bytes"
                )));
            }
            count += 1;
        }
        Ok(count)
    }

    async fn paths_under_page(
        &self,
        folder: &str,
        after: Option<&str>,
        max_entries: usize,
        max_path_bytes: usize,
    ) -> Result<Vec<String>> {
        if max_entries == 0 {
            return Ok(Vec::new());
        }
        let folder_prefix = format!("{folder}/");
        if let Some(after) = after
            && !after.starts_with(&folder_prefix)
        {
            return Err(Error::InvalidPath(
                "path cursor is outside the requested folder".into(),
            ));
        }
        let start = after.unwrap_or(&folder_prefix);
        let max_value = lexicographic_prefix_end(folder_prefix.as_bytes())
            .map(LimitValue::Finite)
            .unwrap_or(LimitValue::Infinite(InfiniteKeys::Positive));
        let config = TraverseConfig {
            min_value: LimitValue::Finite(start.as_bytes().to_vec()),
            min_inclusive: after.is_none(),
            max_value,
            max_inclusive: false,
            reversed: false,
            limit: None,
        };
        let mut stream = self.files().traverse(&config).await?;
        let mut paths = Vec::with_capacity(max_entries.min(256));
        let mut path_bytes = 0usize;
        while let Some(item) = stream.next().await {
            let item = item?;
            if item.value.is_none() {
                continue;
            }
            let key = String::from_utf8(item.key).map_err(|e| Error::InvalidPath(e.to_string()))?;
            if !key.starts_with(&folder_prefix) {
                continue;
            }
            if paths.len() >= max_entries {
                break;
            }
            let next_bytes = path_bytes.checked_add(key.len()).ok_or_else(|| {
                Error::ResourceLimit("file list path bytes overflow usize".into())
            })?;
            if next_bytes > max_path_bytes {
                if paths.is_empty() {
                    return Err(Error::ResourceLimit(format!(
                        "file list paths exceed {max_path_bytes} bytes"
                    )));
                }
                break;
            }
            path_bytes = next_bytes;
            paths.push(key);
        }
        Ok(paths)
    }

    async fn paths_under_matching(
        &self,
        folder: &str,
        key_prefix: Option<&str>,
        max_entries: usize,
        max_path_bytes: usize,
    ) -> Result<Vec<String>> {
        let folder_prefix = format!("{folder}/");
        let traversal_prefix = key_prefix
            .filter(|prefix| prefix.starts_with(&folder_prefix))
            .unwrap_or(&folder_prefix);
        let max_value = lexicographic_prefix_end(traversal_prefix.as_bytes())
            .map(LimitValue::Finite)
            .unwrap_or(LimitValue::Infinite(InfiniteKeys::Positive));
        let config = TraverseConfig {
            min_value: LimitValue::Finite(traversal_prefix.as_bytes().to_vec()),
            min_inclusive: true,
            max_value,
            max_inclusive: false,
            reversed: false,
            limit: None,
        };
        let mut stream = self.files().traverse(&config).await?;
        let mut paths = Vec::new();
        let mut path_bytes = 0usize;
        while let Some(item) = stream.next().await {
            let item = item?;
            if item.value.is_none() {
                continue;
            }
            let key = String::from_utf8(item.key).map_err(|e| Error::InvalidPath(e.to_string()))?;
            if !key.starts_with(&folder_prefix)
                || key_prefix.is_some_and(|key_prefix| !key.starts_with(key_prefix))
            {
                continue;
            }
            if paths.len() >= max_entries {
                return Err(Error::ResourceLimit(format!(
                    "file list exceeds {max_entries} entries"
                )));
            }
            path_bytes = path_bytes.checked_add(key.len()).ok_or_else(|| {
                Error::ResourceLimit("file list path bytes overflow usize".into())
            })?;
            if path_bytes > max_path_bytes {
                return Err(Error::ResourceLimit(format!(
                    "file list paths exceed {max_path_bytes} bytes"
                )));
            }
            paths.push(key);
        }
        Ok(paths)
    }

    async fn shallow_entries_under(&self, folder: &str) -> Result<Vec<(String, Entry)>> {
        let folder_prefix = format!("{folder}/");
        let max_value = lexicographic_prefix_end(folder_prefix.as_bytes())
            .map(LimitValue::Finite)
            .unwrap_or(LimitValue::Infinite(InfiniteKeys::Positive));
        let config = TraverseConfig {
            min_value: LimitValue::Finite(folder_prefix.as_bytes().to_vec()),
            min_inclusive: true,
            max_value,
            max_inclusive: false,
            reversed: false,
            limit: None,
        };
        let mut stream = self.files().traverse(&config).await?;
        let mut output = Vec::new();
        let mut gt = format!("{folder}/");

        while let Some(item) = stream.next().await {
            let item = item?;
            let Some(value) = item.value else { continue };
            let key = std::str::from_utf8(&item.key)
                .map_err(|error| Error::InvalidPath(error.to_string()))?;
            if !key.starts_with(&folder_prefix) || key <= gt.as_str() {
                continue;
            }

            let suffix = key
                .get(folder.len() + 1..)
                .ok_or_else(|| Error::InvalidPath(key.to_string()))?;
            let (name, nested) = match suffix.find('/') {
                Some(index) => (&suffix[..index], true),
                None => (suffix, false),
            };
            gt.clear();
            gt.push_str(folder);
            gt.push('/');
            gt.push_str(name);
            if nested {
                gt.push('0');
            }
            if output.last().is_some_and(|(previous, _)| previous == name) {
                continue;
            }
            output.push((
                name.to_string(),
                Entry {
                    seq: item.seq,
                    key: key.to_string(),
                    value: serde_json::from_slice(&value)?,
                },
            ));
        }
        Ok(output)
    }

    async fn shallow_names_under(&self, folder: &str) -> Result<Vec<String>> {
        let folder_prefix = format!("{folder}/");
        let max_value = lexicographic_prefix_end(folder_prefix.as_bytes())
            .map(LimitValue::Finite)
            .unwrap_or(LimitValue::Infinite(InfiniteKeys::Positive));
        let config = TraverseConfig {
            min_value: LimitValue::Finite(folder_prefix.as_bytes().to_vec()),
            min_inclusive: true,
            max_value,
            max_inclusive: false,
            reversed: false,
            limit: None,
        };
        let mut stream = self.files().traverse(&config).await?;
        let mut output = Vec::new();
        let mut gt = format!("{folder}/");

        while let Some(item) = stream.next().await {
            let item = item?;
            if item.value.is_none() {
                continue;
            }
            let key = std::str::from_utf8(&item.key)
                .map_err(|error| Error::InvalidPath(error.to_string()))?;
            if !key.starts_with(&folder_prefix) || key <= gt.as_str() {
                continue;
            }

            let suffix = key
                .get(folder.len() + 1..)
                .ok_or_else(|| Error::InvalidPath(key.to_string()))?;
            let (name, nested) = match suffix.find('/') {
                Some(index) => (&suffix[..index], true),
                None => (suffix, false),
            };
            gt.clear();
            gt.push_str(folder);
            gt.push('/');
            gt.push_str(name);
            if nested {
                gt.push('0');
            }
            if output.last().is_some_and(|previous| previous == name) {
                continue;
            }
            output.push(name.to_string());
        }
        Ok(output)
    }

    async fn entries_under_matching(
        &self,
        folder: &str,
        key_prefix: Option<&str>,
        max_entries: Option<usize>,
    ) -> Result<Vec<Entry>> {
        let folder_prefix = format!("{folder}/");
        let traversal_prefix = key_prefix
            .filter(|prefix| prefix.starts_with(&folder_prefix))
            .unwrap_or(&folder_prefix);
        let max_value = lexicographic_prefix_end(traversal_prefix.as_bytes())
            .map(LimitValue::Finite)
            .unwrap_or(LimitValue::Infinite(InfiniteKeys::Positive));
        let config = TraverseConfig {
            min_value: LimitValue::Finite(traversal_prefix.as_bytes().to_vec()),
            min_inclusive: true,
            max_value,
            max_inclusive: false,
            reversed: false,
            limit: None,
        };
        let mut stream = self.files().traverse(&config).await?;
        let mut entries = Vec::new();
        while let Some(item) = stream.next().await {
            let item = item?;
            let key = String::from_utf8(item.key).map_err(|e| Error::InvalidPath(e.to_string()))?;
            if !key.starts_with(&folder_prefix)
                || key_prefix.is_some_and(|key_prefix| !key.starts_with(key_prefix))
            {
                continue;
            }
            let Some(value) = item.value else { continue };
            if let Some(limit) = max_entries
                && entries.len() >= limit
            {
                return Err(Error::ResourceLimit(format!(
                    "file list exceeds {limit} entries"
                )));
            }
            entries.push(Entry {
                seq: item.seq,
                key,
                value: serde_json::from_slice(&value)?,
            });
        }
        Ok(entries)
    }

    fn files(&self) -> hyperbee::prefixed::Prefixed {
        self.db.sub(FILES_PREFIX, PrefixedConfig::default())
    }
}

fn lexicographic_prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    for index in (0..end.len()).rev() {
        if end[index] != u8::MAX {
            end[index] += 1;
            end.truncate(index + 1);
            return Some(end);
        }
    }
    None
}

async fn validate_block_map_available(content: &SharedCore, id: &BlobId) -> Result<bool> {
    if id.block_length > 64 {
        return Err(Error::InvalidBlockMap("block map is too large".into()));
    }

    let end = id.block_offset.checked_add(id.block_length).ok_or_else(|| {
        Error::InvalidBlockMap("block-map range overflows u64".into())
    })?;
    let mut total = 0u64;
    for index in id.block_offset..end {
        let Some(buffer) = content.get_with_options(index, nowait()).await? else {
            return Ok(false);
        };
        let mut cursor = 0usize;
        let count = decode_block_map_header(&buffer, &mut cursor)?;
        total = total.checked_add(count).ok_or_else(|| {
            Error::InvalidBlockMap("combined block map count overflows u64".into())
        })?;
        if total > 0x10_0000 {
            return Err(Error::InvalidBlockMap(
                "combined block map is too large".into(),
            ));
        }
        for _ in 0..count {
            let mapped_index = decode_compact_uint(&buffer, &mut cursor)?;
            mapped_index.checked_add(1).ok_or_else(|| {
                Error::InvalidBlockMap("mapped block index overflows u64".into())
            })?;
            let _byte_length = decode_compact_uint(&buffer, &mut cursor)?;
        }
    }
    Ok(true)
}

async fn clear_block_map_entries(content: &SharedCore, id: &BlobId) -> Result<()> {
    let map_end = id.block_offset.checked_add(id.block_length).ok_or_else(|| {
        Error::InvalidBlockMap("block-map range overflows u64".into())
    })?;
    let mut pending_range: Option<(u64, u64)> = None;
    for index in id.block_offset..map_end {
        let buffer = content
            .get_with_options(index, nowait())
            .await?
            .ok_or(Error::BlockNotAvailable)?;
        let mut cursor = 0usize;
        let count = decode_block_map_header(&buffer, &mut cursor)?;
        for _ in 0..count {
            let mapped_index = decode_compact_uint(&buffer, &mut cursor)?;
            let _byte_length = decode_compact_uint(&buffer, &mut cursor)?;
            let mapped_end = mapped_index.checked_add(1).ok_or_else(|| {
                Error::InvalidBlockMap("mapped block index overflows u64".into())
            })?;

            // Map blocks are cleared by the caller after the complete map has
            // been consumed. Clearing one here can otherwise make a later map
            // block disappear before this streaming pass reaches it.
            if mapped_index >= id.block_offset && mapped_index < map_end {
                continue;
            }

            match pending_range {
                Some((start, end))
                    if mapped_index <= end && mapped_end >= start =>
                {
                    pending_range = Some((start.min(mapped_index), end.max(mapped_end)));
                }
                Some((start, end)) => {
                    content.clear(start, end).await?;
                    pending_range = Some((mapped_index, mapped_end));
                }
                None => pending_range = Some((mapped_index, mapped_end)),
            }
        }
    }
    if let Some((start, end)) = pending_range {
        content.clear(start, end).await?;
    }
    Ok(())
}

fn validate_blob_id(id: &BlobId) -> Result<()> {
    if id.is_block_map() {
        if id.block_length == 0 && id.byte_length != 0 {
            return Err(Error::InvalidBlockMap(
                "non-empty block-map blob has no map blocks".into(),
            ));
        }
        return Ok(());
    }

    let expected_blocks = if id.byte_length == 0 {
        0
    } else {
        id.byte_length
            .checked_sub(1)
            .and_then(|value| value.checked_div(BLOB_BLOCK_SIZE as u64))
            .and_then(|value| value.checked_add(1))
            .ok_or_else(|| Error::InvalidBlockMap("blob block count overflows u64".into()))?
    };
    if id.block_length != expected_blocks {
        return Err(Error::InvalidBlockMap(format!(
            "blob blockLength {} does not match byteLength {} (expected {expected_blocks})",
            id.block_length, id.byte_length
        )));
    }
    Ok(())
}

fn nowait() -> ReadOptions {
    ReadOptions {
        wait: Some(false),
        ..ReadOptions::default()
    }
}

fn decode_block_map_header(buffer: &[u8], cursor: &mut usize) -> Result<u64> {
    let version = decode_compact_uint(buffer, cursor)?;
    if version != 0 {
        return Err(Error::InvalidBlockMap(format!(
            "unsupported block map version {version}"
        )));
    }
    let count = decode_compact_uint(buffer, cursor)?;
    if count > 0x10_0000 {
        return Err(Error::InvalidBlockMap(
            "block map array is too large".into(),
        ));
    }
    Ok(count)
}

fn decode_compact_uint(buffer: &[u8], cursor: &mut usize) -> Result<u64> {
    let tag = *buffer
        .get(*cursor)
        .ok_or_else(|| Error::InvalidBlockMap("truncated compact uint".into()))?;
    *cursor += 1;
    match tag {
        0x00..=0xfc => Ok(tag as u64),
        0xfd => read_le(buffer, cursor, 2),
        0xfe => read_le(buffer, cursor, 4),
        0xff => read_le(buffer, cursor, 8),
    }
}

fn read_le(buffer: &[u8], cursor: &mut usize, bytes: usize) -> Result<u64> {
    let end = cursor
        .checked_add(bytes)
        .ok_or_else(|| Error::InvalidBlockMap("compact uint offset overflow".into()))?;
    let slice = buffer
        .get(*cursor..end)
        .ok_or_else(|| Error::InvalidBlockMap("truncated compact uint".into()))?;
    *cursor = end;
    let mut out = 0u64;
    for (shift, byte) in slice.iter().enumerate() {
        out |= (*byte as u64) << (shift * 8);
    }
    Ok(out)
}

async fn open_core(path: &Path) -> Result<Hypercore> {
    tokio::fs::create_dir_all(path).await?;
    let storage = Storage::new_disk(&path.to_path_buf(), false).await?;
    Ok(HypercoreBuilder::new(storage).build().await?)
}

async fn open_manifest_core(
    path: &Path,
    manifest: Manifest,
    key_pair: Option<hypercore::PartialKeypair>,
) -> Result<Hypercore> {
    tokio::fs::create_dir_all(path).await?;
    let storage = Storage::new_disk(&path.to_path_buf(), false).await?;
    let mut builder = HypercoreBuilder::new(storage).manifest(manifest);
    if let Some(key_pair) = key_pair {
        builder = builder.key_pair(key_pair);
    }
    Ok(builder.build().await?)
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
                block_map: None,
            })
        );
        assert_eq!(
            second.value.blob,
            Some(BlobId {
                block_offset: 2,
                block_length: 1,
                byte_offset: BLOB_BLOCK_SIZE as u64 + 1,
                byte_length: 3,
                block_map: None,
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
            .put("/dir/target", b"data", PutOptions::default())
            .await
            .unwrap();
        drive
            .put("/target", b"absolute", PutOptions::default())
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
            "/dir/target"
        );
        assert_eq!(
            drive.entry("/absolute", true).await.unwrap().unwrap().key,
            "/target"
        );
        assert_eq!(drive.get("/absolute").await.unwrap(), None);
    }

    #[tokio::test]
    async fn follow_revalidates_root_like_javascript() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive.symlink("/root-link", "/", None).await.unwrap();
        assert!(matches!(
            drive.entry("/root-link", true).await,
            Err(Error::InvalidPath(_))
        ));
    }

    #[tokio::test]
    async fn invalid_put_leaves_blob_blocks_like_javascript() {
        let drive = Hyperdrive::memory().await.unwrap();
        assert!(matches!(
            drive.put("/", b"orphan", PutOptions::default()).await,
            Err(Error::InvalidPath(_))
        ));
        assert_eq!(drive.content.info().await.unwrap().length, 1);
    }

    #[test]
    fn normalize_path_matches_public_javascript_helper() {
        assert_eq!(Hyperdrive::normalize_path("/a/../b").unwrap(), "/b");
        assert!(Hyperdrive::normalize_path("/").is_err());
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
    async fn bounded_get_rejects_before_materializing_oversized_blob() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive
            .put("/large", b"12345", PutOptions::default())
            .await
            .unwrap();
        assert!(matches!(
            drive.get_limited("/large", 4).await,
            Err(Error::ResourceLimit(_))
        ));
        assert_eq!(
            drive.get_limited("/large", 5).await.unwrap(),
            Some(b"12345".to_vec())
        );
    }

    #[tokio::test]
    async fn bounded_path_listing_avoids_unrelated_prefix_budget() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive.put("/other-a", b"a", PutOptions::default()).await.unwrap();
        drive.put("/other-b", b"b", PutOptions::default()).await.unwrap();
        drive.put("/wanted/a", b"a", PutOptions::default()).await.unwrap();
        assert_eq!(
            drive.paths_prefix_limited("/", "/wanted/", 1).await.unwrap(),
            ["/wanted/a"]
        );
        assert!(matches!(
            drive.paths_recursive_limited("/", 2).await,
            Err(Error::ResourceLimit(_))
        ));
    }

    #[tokio::test]
    async fn bounded_path_listing_enforces_cumulative_path_bytes() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive.put("/aaaa", b"a", PutOptions::default()).await.unwrap();
        drive.put("/bbbb", b"b", PutOptions::default()).await.unwrap();
        assert!(matches!(
            drive.paths_recursive_limited_bytes("/", 2, 9).await,
            Err(Error::ResourceLimit(_))
        ));
        assert_eq!(
            drive.paths_recursive_limited_bytes("/", 2, 10).await.unwrap(),
            ["/aaaa", "/bbbb"]
        );
    }

    #[tokio::test]
    async fn recursive_path_pages_preserve_limits_and_cursor_order() {
        let drive = Hyperdrive::memory().await.unwrap();
        for path in ["/a", "/b", "/c", "/d", "/e"] {
            drive.put(path, path.as_bytes(), PutOptions::default()).await.unwrap();
        }
        assert_eq!(
            drive.validate_paths_recursive_limits("/", 5, 10).await.unwrap(),
            5
        );
        assert!(matches!(
            drive.validate_paths_recursive_limits("/", 4, usize::MAX).await,
            Err(Error::ResourceLimit(_))
        ));
        assert!(matches!(
            drive.validate_paths_recursive_limits("/", 5, 9).await,
            Err(Error::ResourceLimit(_))
        ));

        let first = drive
            .paths_recursive_page_limited_bytes("/", None, 2, 4)
            .await
            .unwrap();
        assert_eq!(first, ["/a", "/b"]);
        let second = drive
            .paths_recursive_page_limited_bytes("/", first.last().map(String::as_str), 2, 4)
            .await
            .unwrap();
        assert_eq!(second, ["/c", "/d"]);
        let third = drive
            .paths_recursive_page_limited_bytes("/", second.last().map(String::as_str), 2, 4)
            .await
            .unwrap();
        assert_eq!(third, ["/e"]);
        assert!(drive
            .paths_recursive_page_limited_bytes("/dir", Some("/other"), 2, 16)
            .await
            .is_err());
    }

    #[test]
    fn prefix_end_bounds_lexicographic_range() {
        assert_eq!(lexicographic_prefix_end(b"/a"), Some(b"/b".to_vec()));
        assert_eq!(
            lexicographic_prefix_end(&[b'/', 0xfe, 0xff]),
            Some(vec![b'/', 0xff])
        );
        assert_eq!(lexicographic_prefix_end(&[0xff]), None);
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
            ["/dir/b", "/dir/nested/c"]
        );
        let recursive = drive
            .list("/dir", ListOptions { recursive: true })
            .await
            .unwrap();
        assert_eq!(recursive.len(), 2);
        assert_eq!(drive.readdir("/").await.unwrap(), ["a", "dir"]);
    }

    #[tokio::test]
    async fn shallow_listing_matches_javascript_dash_order() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive
            .put("/one/two", b"nested", PutOptions::default())
            .await
            .unwrap();
        drive
            .put("/one-two", b"flat", PutOptions::default())
            .await
            .unwrap();
        assert_eq!(drive.readdir("/").await.unwrap(), ["one-two", "one"]);
        assert_eq!(
            drive
                .list("/", ListOptions { recursive: false })
                .await
                .unwrap()
                .into_iter()
                .map(|entry| entry.key)
                .collect::<Vec<_>>(),
            ["/one-two", "/one/two"]
        );
    }

    #[tokio::test]
    async fn shallow_listing_matches_javascript_prefix_bump_collision() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive
            .put("/a/x", b"nested", PutOptions::default())
            .await
            .unwrap();
        drive
            .put("/a0", b"sibling", PutOptions::default())
            .await
            .unwrap();

        assert_eq!(drive.readdir("/").await.unwrap(), ["a"]);
        assert_eq!(
            drive
                .list("/", ListOptions { recursive: false })
                .await
                .unwrap()
                .into_iter()
                .map(|entry| entry.key)
                .collect::<Vec<_>>(),
            ["/a/x"]
        );
    }

    #[tokio::test]
    async fn default_list_is_recursive_like_javascript() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive
            .put("/dir/a", b"a", PutOptions::default())
            .await
            .unwrap();
        drive
            .put("/dir/nested/b", b"b", PutOptions::default())
            .await
            .unwrap();
        assert_eq!(
            drive
                .list("/dir", ListOptions::default())
                .await
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn follows_exactly_the_javascript_symlink_limit() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive
            .put("/file.0.txt", b"hi", PutOptions::default())
            .await
            .unwrap();
        for i in 1..=17 {
            drive
                .symlink(
                    &format!("/file.{i}.txt"),
                    &format!("/file.{}.txt", i - 1),
                    None,
                )
                .await
                .unwrap();
        }
        assert!(matches!(
            drive.entry("/file.16.txt", true).await,
            Err(Error::SymlinkLoop)
        ));
        assert_eq!(
            drive
                .entry("/file.15.txt", true)
                .await
                .unwrap()
                .unwrap()
                .key,
            "/file.0.txt"
        );
    }

    #[tokio::test]
    async fn sixteenth_symlink_target_is_not_fetched() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive.symlink("/link.0", "/missing", None).await.unwrap();
        for i in 1..16 {
            drive
                .symlink(&format!("/link.{i}"), &format!("/link.{}", i - 1), None)
                .await
                .unwrap();
        }
        assert!(matches!(
            drive.entry("/link.15", true).await,
            Err(Error::SymlinkLoop)
        ));
    }

    #[tokio::test]
    async fn reads_and_clears_javascript_hyperblobs_block_maps() {
        let drive = Hyperdrive::memory().await.unwrap();
        {
            drive.content.append(b"hello").await.unwrap();
            drive.content.append(b"world").await.unwrap();
            // block-map v0, two entries: (block 0, 5 bytes), (block 1, 5 bytes)
            drive.content.append(&[0, 2, 0, 5, 1, 5]).await.unwrap();
        }
        drive
            .put_entry(
                "/dedup",
                FileValue::file(
                    BlobId {
                        block_offset: 2,
                        block_length: 1,
                        byte_offset: 10,
                        byte_length: 6,
                        block_map: Some(true),
                    },
                    false,
                    None,
                ),
            )
            .await
            .unwrap();
        assert_eq!(drive.get("/dedup").await.unwrap().unwrap(), b"helloworld");
        assert!(drive.clear("/dedup").await.unwrap());
        assert!(matches!(
            drive.get("/dedup").await,
            Err(Error::BlockNotAvailable)
        ));
    }

    #[tokio::test]
    async fn block_map_clear_defers_map_block_references() {
        let drive = Hyperdrive::memory().await.unwrap();
        // The first map block references the second map block itself. A streaming
        // clear must not delete block 1 until it has read block 1's map payload.
        drive.content.append(&[0, 1, 1, 1]).await.unwrap();
        drive.content.append(&[0, 0]).await.unwrap();
        drive
            .put_entry(
                "/self-map",
                FileValue::file(
                    BlobId {
                        block_offset: 0,
                        block_length: 2,
                        byte_offset: 0,
                        byte_length: 1,
                        block_map: Some(true),
                    },
                    false,
                    None,
                ),
            )
            .await
            .unwrap();

        assert!(drive.clear("/self-map").await.unwrap());
        assert!(matches!(
            drive.content.get_with_options(0, nowait()).await.unwrap(),
            None
        ));
        assert!(matches!(
            drive.content.get_with_options(1, nowait()).await.unwrap(),
            None
        ));
    }

    #[tokio::test]
    async fn compare_matches_javascript_sequence_ordering() {
        let drive = Hyperdrive::memory().await.unwrap();
        let a = drive.put("/x", b"a", PutOptions::default()).await.unwrap();
        let b = drive.put("/x", b"b", PutOptions::default()).await.unwrap();
        assert_eq!(Hyperdrive::compare(&a, &b), -1);
        assert_eq!(Hyperdrive::compare(&b, &a), 1);
        assert_eq!(Hyperdrive::compare(&a, &a), 0);
    }

    #[tokio::test]
    async fn current_blobs_length_matches_metadata_maximum() {
        let drive = Hyperdrive::memory().await.unwrap();
        assert_eq!(drive.get_blobs_length().await.unwrap(), 0);
        drive.put("/a", b"a", PutOptions::default()).await.unwrap();
        assert_eq!(drive.get_blobs_length().await.unwrap(), 1);
        drive.put("/a", b"b", PutOptions::default()).await.unwrap();
        assert_eq!(drive.get_blobs_length().await.unwrap(), 2);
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
    async fn range_read_does_not_fetch_nonintersecting_ordinary_blocks() {
        let drive = Hyperdrive::memory().await.unwrap();
        let mut bytes = vec![b'a'; BLOB_BLOCK_SIZE];
        bytes.extend_from_slice(b"tail");
        drive
            .put("/x", &bytes, PutOptions::default())
            .await
            .unwrap();
        drive.content.clear(0, 1).await.unwrap();

        assert_eq!(
            drive
                .get_range(
                    "/x",
                    BLOB_BLOCK_SIZE as u64,
                    Some(BLOB_BLOCK_SIZE as u64 + 3),
                )
                .await
                .unwrap()
                .unwrap(),
            b"tail"
        );
    }

    #[tokio::test]
    async fn range_read_does_not_fetch_nonintersecting_block_map_blocks() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive.content.append(b"hello").await.unwrap();
        drive.content.append(b"world").await.unwrap();
        drive.content.append(&[0, 2, 0, 5, 1, 5]).await.unwrap();
        drive
            .put_entry(
                "/dedup-range",
                FileValue::file(
                    BlobId {
                        block_offset: 2,
                        block_length: 1,
                        byte_offset: 10,
                        byte_length: 6,
                        block_map: Some(true),
                    },
                    false,
                    None,
                ),
            )
            .await
            .unwrap();
        drive.content.clear(0, 1).await.unwrap();

        assert_eq!(
            drive
                .get_range("/dedup-range", 5, Some(9))
                .await
                .unwrap()
                .unwrap(),
            b"world"
        );
    }

    #[tokio::test]
    async fn disk_reopen_recreates_the_deterministic_content_core() {
        let temp = tempfile::tempdir().unwrap();
        let content_key;
        {
            let drive = Hyperdrive::create(temp.path()).await.unwrap();
            drive
                .put("/persisted", b"yes", PutOptions::default())
                .await
                .unwrap();
            content_key = drive.content_key();
        }
        tokio::fs::remove_dir_all(temp.path().join("content"))
            .await
            .unwrap();
        let drive = Hyperdrive::create(temp.path()).await.unwrap();
        assert_eq!(drive.content_key(), content_key);
        assert!(matches!(
            drive.get("/persisted").await,
            Err(Error::BlockNotAvailable)
        ));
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

    #[tokio::test]
    async fn from_cores_accepts_the_exact_derived_content_identity() {
        let original = Hyperdrive::memory().await.unwrap();
        original
            .put("/assembled", b"yes", PutOptions::default())
            .await
            .unwrap();
        let assembled = Hyperdrive::from_cores(
            original.metadata_core().clone(),
            original.content_core().clone(),
        )
        .await
        .unwrap();
        assert_eq!(assembled.key(), original.key());
        assert_eq!(assembled.content_key(), original.content_key());
        assert_eq!(assembled.get("/assembled").await.unwrap().unwrap(), b"yes");
    }

    #[tokio::test]
    async fn from_cores_rejects_an_unrelated_content_identity() {
        let metadata_drive = Hyperdrive::memory().await.unwrap();
        let unrelated_drive = Hyperdrive::memory().await.unwrap();
        let result = Hyperdrive::from_cores(
            metadata_drive.metadata_core().clone(),
            unrelated_drive.content_core().clone(),
        )
        .await;
        assert!(matches!(
            result,
            Err(Error::Replication(message))
                if message == "content core does not match the metadata manifest"
        ));
    }

    #[test]
    fn file_value_json_matches_javascript_shape() {
        let value = FileValue::file(
            BlobId {
                block_offset: 1,
                block_length: 2,
                byte_offset: 3,
                byte_length: 4,
                block_map: None,
            },
            false,
            None,
        );
        assert_eq!(
            String::from_utf8(serde_json::to_vec(&value).unwrap()).unwrap(),
            r#"{"executable":false,"linkname":null,"blob":{"blockOffset":1,"byteOffset":3,"blockLength":2,"byteLength":4},"metadata":null}"#
        );
    }

    #[test]
    fn block_map_blob_json_matches_javascript_property_order() {
        let blob = BlobId {
            block_offset: 1,
            byte_offset: 3,
            block_length: 2,
            byte_length: 4,
            block_map: Some(true),
        };
        assert_eq!(
            String::from_utf8(serde_json::to_vec(&blob).unwrap()).unwrap(),
            r#"{"blockOffset":1,"byteOffset":3,"blockLength":2,"byteLength":4,"blockMap":true}"#
        );
    }

    #[test]
    fn files_sub_database_prefix_matches_sub_encoder() {
        let key = [FILES_PREFIX, b"\0", b"/file"].concat();
        assert_eq!(key, b"files\0/file");
    }
}
