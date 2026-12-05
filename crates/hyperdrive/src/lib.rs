//! Rust implementation of the Hyperdrive metadata and Hyperblobs data model.
//!
//! Files are indexed in the same Hyperbee `files\0` sub-database used by
//! JavaScript Hyperdrive, and content uses Hyperblobs-compatible identifiers.
//! Buffered `put` uses Hyperblobs' 64 KiB default chunks, while stream and
//! deduplicated writes preserve their JavaScript block/chunk boundaries. See
//! `COMPATIBILITY.md` for the Hypercore-v11 boundary.

#![forbid(unsafe_code)]

mod crypto;
mod error;
mod file_blob;
mod path;
mod types;

pub use crypto::{content_manifest, discovery_key};
pub use error::{Error, Result};
pub use types::{
    BlobId, DiffEntry, EntriesOptions, EntriesReadOptions, Entry, EntryOptions, FileValue,
    HyperdriveMonitorSnapshot, ListOptions, ListReadOptions, MirrorChange, MirrorCounts,
    MirrorOperation, MirrorOptions, MirrorProgressSnapshot, MirrorReport, MirrorTransformer,
    PutOptions, ReadOptions, ReadStreamOptions, TransferStats, UpdateOptions, WriteOptions,
};

use futures::{
    StreamExt,
    stream::{self, BoxStream},
};
use hyperbee::prefixed::PrefixedConfig;
use hyperbee::traverse::{InfiniteKeys, LimitValue, TraverseConfig};
use hyperbee::{Hyperbee, Metadata};
use hypercore::replication::protomux::Frame;
use hypercore::replication::{
    Download as CoreDownload, DownloadOptions, FindingPeers, ReadOptions as CoreReadOptions,
    ReplicationTransferMonitor, ReplicationTransferStats, SharedCore,
    UpdateOptions as CoreUpdateOptions,
};
#[cfg(feature = "corestore")]
use hypercore::{Corestore, CorestoreGetOptions, CorestoreHandle};
use hypercore::{Hypercore, HypercoreBuilder, Manifest, Storage};
use peeroxide::SwarmConnection;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub const BLOB_BLOCK_SIZE: usize = 64 * 1024;
const MAX_MAP_BLOCKS: u64 = 64;
const ENTRIES_PER_MAP_BLOCK: usize = 8192;
const FILES_PREFIX: &[u8] = b"files";

/// A writable Hyperdrive backed by a metadata Hyperbee and content Hypercore.
pub struct Hyperdrive {
    db: Hyperbee,
    metadata: SharedCore,
    content: SharedCore,
    key: [u8; 32],
    content_key: [u8; 32],
    base_path: Option<PathBuf>,
    content_write_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
    monitors: std::sync::Arc<std::sync::Mutex<Vec<std::sync::Weak<MonitorControl>>>>,
    owns_cores: bool,
}

/// RAII peer-discovery guard covering both metadata and content cores.
#[derive(Debug)]
pub struct HyperdriveFindingPeers {
    metadata: FindingPeers,
    content: FindingPeers,
}

impl HyperdriveFindingPeers {
    /// End peer discovery early. Dropping the guard has the same effect.
    pub fn done(&mut self) {
        self.metadata.done();
        self.content.done();
    }
}

/// Atomic Hyperdrive metadata batch. Content blocks are appended eagerly,
/// matching JavaScript Hyperdrive's Hyperblobs + Hyperbee batch behavior.
pub struct HyperdriveBatch {
    parent: Hyperdrive,
    db: hyperbee::Batch,
    closed: std::sync::atomic::AtomicBool,
}

/// A metadata version transition for a watched Hyperdrive folder.
#[derive(Clone)]
pub struct HyperdriveWatchEvent {
    pub current: Hyperdrive,
    pub previous: Hyperdrive,
}

/// Rust Hyperblobs facade backed by this drive's content core.
#[derive(Clone)]
pub struct Hyperblobs {
    drive: Hyperdrive,
}

/// Incremental Hyperdrive writer. Each non-empty `write` call is stored as one
/// Hyperblobs content block, matching JavaScript `BlobWriteStream`.
pub struct HyperdriveWriteStream {
    drive: Hyperdrive,
    name: String,
    options: PutOptions,
    _guard: tokio::sync::OwnedMutexGuard<()>,
    block_offset: u64,
    byte_offset: u64,
    block_length: u64,
    byte_length: u64,
    block_map: bool,
    dedup: bool,
    map_entries: Vec<(u64, u64)>,
    hashes: HashMap<[u8; 32], u64>,
    next_block_index: u64,
}

impl Hyperblobs {
    pub fn core(&self) -> &SharedCore {
        &self.drive.content
    }

    #[expect(
        clippy::misnamed_getters,
        reason = "Hyperblobs.key is the backing content Hypercore key, not the parent Hyperdrive metadata key"
    )]
    pub fn key(&self) -> [u8; 32] {
        self.drive.content_key
    }

    pub async fn put(&self, bytes: &[u8]) -> Result<BlobId> {
        self.drive.put_blob(bytes).await
    }

    pub async fn get(&self, id: &BlobId) -> Result<Vec<u8>> {
        self.get_with_options(id, ReadOptions::default()).await
    }

    pub async fn get_with_options(&self, id: &BlobId, options: ReadOptions) -> Result<Vec<u8>> {
        self.drive
            .get_blob_limited(id, usize::MAX, core_read_options(options))
            .await
    }

    /// Read up to `length` bytes from this blob. Exact EOF returns an empty
    /// buffer; an offset beyond EOF returns `None`.
    pub async fn read_at(&self, id: &BlobId, offset: u64, length: u32) -> Result<Option<Vec<u8>>> {
        self.drive
            .read_blob_range(
                id,
                offset,
                BlobRangeEnd::Length(length),
                core_read_options(ReadOptions::default()),
            )
            .await
    }

    pub async fn has(&self, id: &BlobId) -> Result<bool> {
        has_blob(&self.drive.content, id).await
    }

    pub async fn clear(&self, id: &BlobId) -> Result<()> {
        clear_blob(&self.drive.content, id).await
    }
}

#[derive(Clone)]
enum DownloadPlan {
    Metadata(DownloadOptions),
    Content(DownloadOptions),
    Blob(BlobId),
}

#[derive(Clone, Copy)]
enum BlobRangeEnd {
    Inclusive(Option<u64>),
    Length(u32),
}

/// Cancellable Hyperdrive download spanning metadata and Hyperblobs ranges.
#[derive(Clone)]
pub struct HyperdriveDownload {
    metadata: SharedCore,
    content: SharedCore,
    plans: Vec<DownloadPlan>,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    current: std::sync::Arc<std::sync::Mutex<Option<CoreDownload>>>,
    run_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
}

/// Snapshot-based Hyperdrive transfer monitor. Unlike the JavaScript timer
/// wrapper this owns no background task; callers sample it when useful.
pub struct HyperdriveMonitor {
    drive: Hyperdrive,
    entry_specific: bool,
    control: std::sync::Arc<MonitorControl>,
    start_time_ms: u64,
    last_sample: Instant,
    baseline_upload_blocks: u64,
    baseline_upload_bytes: u64,
    baseline_download_blocks: u64,
    baseline_download_bytes: u64,
    last_upload_bytes: u64,
    last_download_bytes: u64,
    target_bytes: u64,
    target_blocks: u64,
}

#[derive(Debug)]
struct MonitorControl {
    closed: std::sync::atomic::AtomicBool,
    range_monitor: std::sync::Mutex<Option<ReplicationTransferMonitor>>,
}

impl MonitorControl {
    fn close(&self) {
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
        self.range_monitor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
    }
}

#[derive(Clone, Copy, Default)]
struct MonitorCounters {
    upload_blocks: u64,
    upload_bytes: u64,
    download_blocks: u64,
    download_bytes: u64,
}

impl From<ReplicationTransferStats> for MonitorCounters {
    fn from(stats: ReplicationTransferStats) -> Self {
        Self {
            upload_blocks: stats.uploaded_blocks,
            upload_bytes: stats.uploaded_bytes,
            download_blocks: stats.downloaded_blocks,
            download_bytes: stats.downloaded_bytes,
        }
    }
}

impl MonitorCounters {
    fn saturating_add(self, other: Self) -> Self {
        Self {
            upload_blocks: self.upload_blocks.saturating_add(other.upload_blocks),
            upload_bytes: self.upload_bytes.saturating_add(other.upload_bytes),
            download_blocks: self.download_blocks.saturating_add(other.download_blocks),
            download_bytes: self.download_bytes.saturating_add(other.download_bytes),
        }
    }
}

impl Clone for Hyperdrive {
    fn clone(&self) -> Self {
        Self {
            db: self.db.clone(),
            metadata: self.metadata.clone(),
            content: self.content.clone(),
            key: self.key,
            content_key: self.content_key,
            base_path: self.base_path.clone(),
            content_write_lock: self.content_write_lock.clone(),
            monitors: self.monitors.clone(),
            // A clone is a borrowed handle to the same logical drive. Only the
            // original main session owns the underlying Hypercore lifecycle.
            owns_cores: false,
        }
    }
}

impl HyperdriveMonitor {
    fn current_counters(&self) -> MonitorCounters {
        let range_monitor = self
            .control
            .range_monitor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let current = if let Some(monitor) = range_monitor {
            monitor.stats().into()
        } else if self.entry_specific {
            self.drive.content.replication_transfer_stats().into()
        } else {
            MonitorCounters::from(self.drive.metadata.replication_transfer_stats())
                .saturating_add(self.drive.content.replication_transfer_stats().into())
        };
        MonitorCounters {
            upload_blocks: current
                .upload_blocks
                .saturating_sub(self.baseline_upload_blocks),
            upload_bytes: current
                .upload_bytes
                .saturating_sub(self.baseline_upload_bytes),
            download_blocks: current
                .download_blocks
                .saturating_sub(self.baseline_download_blocks),
            download_bytes: current
                .download_bytes
                .saturating_sub(self.baseline_download_bytes),
        }
    }

    /// Sample current transfer statistics. Speed is calculated from the bytes
    /// transferred since the previous sample rather than from a background timer.
    pub async fn snapshot(&mut self) -> Result<HyperdriveMonitorSnapshot> {
        if self
            .control
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(Error::MonitorClosed);
        }
        let counters = self.current_counters();
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_sample).as_secs_f64();
        let upload_speed = if elapsed > 0.0 {
            counters.upload_bytes.saturating_sub(self.last_upload_bytes) as f64 / elapsed
        } else {
            0.0
        };
        let download_speed = if elapsed > 0.0 {
            counters
                .download_bytes
                .saturating_sub(self.last_download_bytes) as f64
                / elapsed
        } else {
            0.0
        };
        self.last_sample = now;
        self.last_upload_bytes = counters.upload_bytes;
        self.last_download_bytes = counters.download_bytes;

        let peers = self.drive.content.replication_stats().await.peers;
        let percentage = |blocks: u64| {
            if self.target_blocks == 0 {
                0.0
            } else {
                ((blocks as f64 / self.target_blocks as f64) * 10_000.0).round() / 100.0
            }
        };
        Ok(HyperdriveMonitorSnapshot {
            peers,
            upload: TransferStats {
                start_time_ms: self.start_time_ms,
                percentage: percentage(counters.upload_blocks),
                peers,
                speed: upload_speed,
                blocks: counters.upload_blocks,
                total_bytes: counters.upload_bytes,
                monitoring_bytes: counters.upload_bytes,
                target_bytes: self.target_bytes,
                target_blocks: self.target_blocks,
            },
            download: TransferStats {
                start_time_ms: self.start_time_ms,
                percentage: percentage(counters.download_blocks),
                peers,
                speed: download_speed,
                blocks: counters.download_blocks,
                total_bytes: counters.download_bytes,
                monitoring_bytes: counters.download_bytes,
                target_bytes: self.target_bytes,
                target_blocks: self.target_blocks,
            },
        })
    }

    /// Stop observing this drive and release any block-range registration.
    pub fn close(&mut self) {
        self.control.close();
    }

    pub fn closed(&self) -> bool {
        self.control
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
    }
}

impl Hyperdrive {
    /// Normalize a path using the same rules as JavaScript `Hyperdrive.normalizePath`.
    pub fn normalize_path(name: &str) -> Result<String> {
        path::normalize(name, false)
    }

    /// Derive the content manifest like JavaScript `Hyperdrive.getContentManifest`.
    pub fn get_content_manifest(manifest: &Manifest, metadata_key: &[u8; 32]) -> Option<Manifest> {
        content_manifest(manifest, metadata_key)
    }

    /// Derive the content key like JavaScript `Hyperdrive.getContentKey`.
    pub fn get_content_key(
        manifest: &Manifest,
        metadata_key: &[u8; 32],
    ) -> Result<Option<[u8; 32]>> {
        Self::get_content_manifest(manifest, metadata_key)
            .map(|manifest| hypercore::hypercore_key(&manifest, false).map_err(Error::from))
            .transpose()
    }

    /// Resolve the default drive metadata key like JavaScript `Hyperdrive.getDriveKey`.
    #[cfg(feature = "corestore")]
    pub async fn get_drive_key(corestore: &Corestore) -> Result<[u8; 32]> {
        let core = corestore
            .get(CorestoreGetOptions {
                name: Some("db".into()),
                exclusive: true,
                ..CorestoreGetOptions::default()
            })
            .await?;
        let key = core.key().await?;
        core.close().await?;
        Ok(key)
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
            content_write_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            monitors: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            owns_cores: true,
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
        let blobs_manifest = content_manifest(&manifest, &key).ok_or_else(|| {
            Error::Replication("new metadata core has no content manifest".into())
        })?;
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
            content_write_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            monitors: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            owns_cores: true,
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
            content_write_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            monitors: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            owns_cores: true,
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
            content_write_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            monitors: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            owns_cores: true,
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

    /// Return the Hyperblobs facade used by file entries.
    pub fn get_blobs(&self) -> Hyperblobs {
        Hyperblobs {
            drive: self.clone(),
        }
    }

    /// Create a transfer monitor. Passing a path scopes content counters to
    /// that entry's Hyperblobs block range; omitting it monitors metadata and
    /// content traffic for the whole drive.
    pub async fn monitor(&self, name: Option<&str>) -> Result<HyperdriveMonitor> {
        let entry = if let Some(name) = name {
            self.entry(name, false).await?
        } else {
            None
        };
        if let Some(entry) = &entry
            && entry.value.blob.is_none()
            && entry.value.linkname.is_some()
        {
            return Err(Error::IsSymlink(entry.key.clone()));
        }
        let entry_specific = entry.is_some();
        let (range_monitor, target_bytes, target_blocks) = entry
            .as_ref()
            .and_then(|entry| entry.value.blob.as_ref())
            .map(|blob| {
                let end = blob.block_offset.saturating_add(blob.block_length);
                (
                    Some(
                        self.content
                            .monitor_replication_range(blob.block_offset, end),
                    ),
                    blob.byte_length,
                    blob.block_length,
                )
            })
            .unwrap_or((None, 0, 0));
        let baseline = if range_monitor.is_some() {
            MonitorCounters::default()
        } else if entry_specific {
            self.content.replication_transfer_stats().into()
        } else {
            MonitorCounters::from(self.metadata.replication_transfer_stats())
                .saturating_add(self.content.replication_transfer_stats().into())
        };
        let now = Instant::now();
        let start_time_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        let control = std::sync::Arc::new(MonitorControl {
            closed: std::sync::atomic::AtomicBool::new(false),
            range_monitor: std::sync::Mutex::new(range_monitor),
        });
        {
            let mut monitors = self
                .monitors
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            monitors.retain(|monitor| monitor.strong_count() != 0);
            monitors.push(std::sync::Arc::downgrade(&control));
        }
        Ok(HyperdriveMonitor {
            drive: self.clone(),
            entry_specific,
            control,
            start_time_ms,
            last_sample: now,
            baseline_upload_blocks: baseline.upload_blocks,
            baseline_upload_bytes: baseline.upload_bytes,
            baseline_download_blocks: baseline.download_blocks,
            baseline_download_bytes: baseline.download_bytes,
            last_upload_bytes: 0,
            last_download_bytes: 0,
            target_bytes,
            target_blocks,
        })
    }

    /// Stream a file without materializing the complete blob. `None` means the
    /// path is missing or is a symlink, matching `drive.get()`'s non-file semantics.
    pub async fn create_read_stream(
        &self,
        name: &str,
        options: ReadStreamOptions,
    ) -> Result<Option<BoxStream<'static, Result<Vec<u8>>>>> {
        self.create_read_stream_with_options(name, options, ReadOptions::default())
            .await
    }

    /// Stream a file with operation-local wait/timeout controls.
    pub async fn create_read_stream_with_options(
        &self,
        name: &str,
        options: ReadStreamOptions,
        read: ReadOptions,
    ) -> Result<Option<BoxStream<'static, Result<Vec<u8>>>>> {
        let Some(entry) = self
            .entry_with_options(
                name,
                EntryOptions {
                    follow: false,
                    read,
                },
            )
            .await?
        else {
            return Ok(None);
        };
        let Some(blob) = entry.value.blob else {
            return Ok(None);
        };
        validate_blob_id(&blob)?;
        if options.chunk_size == 0 {
            return Err(Error::ResourceLimit(
                "read stream chunk size must be greater than zero".into(),
            ));
        }
        let logical_length =
            blob_logical_byte_length(&self.content, &blob, core_read_options(read)).await?;
        let start = options.start.min(logical_length);
        let requested_end = if let Some(length) = options.length {
            start.checked_add(length).ok_or_else(|| {
                Error::ResourceLimit("read stream byte range overflows u64".into())
            })?
        } else if let Some(end) = options.end {
            end.checked_add(1).ok_or_else(|| {
                Error::ResourceLimit("read stream inclusive end overflows u64".into())
            })?
        } else {
            logical_length
        };
        let end = requested_end.min(logical_length).max(start);
        let state = (
            self.clone(),
            blob,
            start,
            end,
            options.chunk_size as u64,
            core_read_options(read),
        );
        let stream = stream::try_unfold(
            state,
            |(drive, blob, cursor, end, chunk, read_options)| async move {
                if cursor >= end {
                    return Ok(None);
                }
                let next = cursor.saturating_add(chunk).min(end);
                let bytes = drive
                    .get_blob_range(&blob, cursor, Some(next - 1), read_options.clone())
                    .await?;
                Ok(Some((bytes, (drive, blob, next, end, chunk, read_options))))
            },
        )
        .boxed();
        Ok(Some(stream))
    }

    /// Create an incremental Hyperblobs writer. Each non-empty write is one
    /// content block, matching JavaScript Hyperblobs stream boundaries.
    pub async fn create_write_stream(
        &self,
        name: impl Into<String>,
        options: PutOptions,
    ) -> Result<HyperdriveWriteStream> {
        self.create_write_stream_with_options(
            name,
            WriteOptions {
                put: options,
                ..WriteOptions::default()
            },
        )
        .await
    }

    /// Create a writer with JavaScript Hyperblobs block-map/dedup controls.
    pub async fn create_write_stream_with_options(
        &self,
        name: impl Into<String>,
        options: WriteOptions,
    ) -> Result<HyperdriveWriteStream> {
        let name = name.into();
        let guard = self.content_write_lock.clone().lock_owned().await;
        let info = self.content.info().await?;
        let byte_offset = u64::try_from(info.byte_length)
            .map_err(|_| Error::InvalidBlockMap("negative content byte length".into()))?;
        let block_map = options.block_map || options.dedup;
        let mut hashes = HashMap::new();
        if options.dedup
            && let Some(entry) = self.entry(&name, false).await?
            && let Some(blob) = entry.value.blob.as_ref()
        {
            hashes = self.blob_hashes(blob, CoreReadOptions::default()).await?;
        }
        Ok(HyperdriveWriteStream {
            drive: self.clone(),
            name,
            options: options.put,
            _guard: guard,
            block_offset: info.length,
            byte_offset,
            block_length: 0,
            byte_length: 0,
            block_map,
            dedup: options.dedup,
            map_entries: Vec::new(),
            hashes,
            next_block_index: info.length,
        })
    }

    /// Replicate both Hyperdrive cores over one Peeroxide/Hyperswarm connection.
    pub async fn replicate(
        &self,
        mut connection: SwarmConnection,
    ) -> Result<tokio::task::JoinHandle<Result<()>>> {
        let handshake_hash = *connection.peer.stream.handshake_hash();
        let remote_public_key = *connection.remote_public_key();
        let (metadata, metadata_open) = self
            .metadata
            .create_protocol_channel(1, connection.is_initiator, handshake_hash)
            .await?;
        self.metadata
            .set_replication_remote_public_key(metadata.peer(), remote_public_key)
            .await?;
        let (content, content_open) = self
            .content
            .create_protocol_channel(2, connection.is_initiator, handshake_hash)
            .await?;
        self.content
            .set_replication_remote_public_key(content.peer(), remote_public_key)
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

    /// Stable Hypercore identifier for the metadata core.
    pub fn id(&self) -> &str {
        self.metadata.id()
    }

    /// Hyperdrive 13 always supports per-entry metadata.
    pub const fn supports_metadata(&self) -> bool {
        true
    }

    /// Toggle replication activity on both metadata and content cores.
    pub async fn set_active(&self, active: bool) -> Result<()> {
        self.metadata.set_active(active).await?;
        self.content.set_active(active).await?;
        Ok(())
    }

    /// Close every transfer monitor created from this drive family.
    ///
    /// This matches JavaScript Hyperdrive `closeMonitors()`: held monitor handles
    /// become closed immediately and any range-specific accounting is detached.
    pub async fn close_monitors(&self) {
        let monitors = {
            let mut registry = self
                .monitors
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let active = registry
                .iter()
                .filter_map(std::sync::Weak::upgrade)
                .collect::<Vec<_>>();
            registry.retain(|monitor| monitor.strong_count() != 0);
            active
        };
        for monitor in monitors {
            monitor.close();
        }
    }

    /// Close the main drive session. Borrowed clones and checkouts only release
    /// their read caches and never tear down the shared underlying cores.
    pub async fn close(&self) -> Result<()> {
        self.close_monitors().await;
        self.db.clear_read_cache().await;
        if !self.owns_cores {
            return Ok(());
        }
        self.metadata.close().await?;
        self.content.close().await?;
        Ok(())
    }

    pub async fn version(&self) -> Result<u64> {
        Ok(self.db.version().await?)
    }

    /// Whether the metadata view can currently be mutated.
    pub async fn writable(&self) -> bool {
        self.db.writable().await
    }

    /// Whether the metadata view can currently be read.
    pub async fn readable(&self) -> bool {
        self.db.readable().await
    }

    /// Ask peers for a newer authenticated Hyperdrive metadata head.
    pub async fn update(&self) -> Result<bool> {
        self.update_with_options(UpdateOptions::default()).await
    }

    /// Ask peers for a newer authenticated metadata head with operation-local wait controls.
    pub async fn update_with_options(&self, options: UpdateOptions) -> Result<bool> {
        Ok(self
            .db
            .update_with_options(CoreUpdateOptions {
                wait: options.wait,
                timeout_ms: Some(options.timeout_ms),
                ..CoreUpdateOptions::default()
            })
            .await?)
    }

    /// Hold peer discovery open for both Hyperdrive cores until this guard is dropped.
    pub fn finding_peers(&self) -> HyperdriveFindingPeers {
        HyperdriveFindingPeers {
            metadata: self.metadata.finding_peers(),
            content: self.content.finding_peers(),
        }
    }

    /// Create a read-only metadata view at an earlier Hyperdrive version.
    /// Blob blocks are shared because Hyperblobs is append-only between truncations.
    pub async fn checkout(&self, version: u64) -> Result<Self> {
        Ok(self.with_db(self.db.checkout(version).await?))
    }

    /// Freeze the current metadata version into a read-only view.
    pub async fn snapshot(&self) -> Result<Self> {
        Ok(self.with_db(self.db.snapshot().await?))
    }

    /// Stream sorted file entries using Hyperbee-compatible range bounds.
    pub async fn entries_stream(
        &self,
        options: EntriesOptions,
    ) -> Result<BoxStream<'static, Result<Entry>>> {
        self.entries_stream_with_read_options(options, ReadOptions::default())
            .await
    }

    /// Stream sorted file entries with operation-local missing-data policy.
    pub async fn entries_stream_with_read_options(
        &self,
        options: EntriesOptions,
        read: ReadOptions,
    ) -> Result<BoxStream<'static, Result<Entry>>> {
        self.entries_stream_with_options(EntriesReadOptions {
            range: options,
            read,
            ..EntriesReadOptions::default()
        })
        .await
    }

    /// Full JavaScript-compatible entries controls, including list-style ignore filtering.
    pub async fn entries_stream_with_options(
        &self,
        options: EntriesReadOptions,
    ) -> Result<BoxStream<'static, Result<Entry>>> {
        let config = entries_traverse_config(&options.range);
        let db = self
            .db
            .with_read_options(core_read_options(options.read))
            .await?;
        let ignored = std::sync::Arc::new(normalize_mirror_ignored(&options.ignore)?);
        let stream = db
            .sub(FILES_PREFIX, PrefixedConfig::default())
            .traverse(&config)
            .await?;
        Ok(stream
            .filter_map(move |item| {
                let ignored = ignored.clone();
                async move {
                    match item {
                        Err(error) => Some(Err(Error::from(error))),
                        Ok(item) => {
                            let value = item.value?;
                            let key = match String::from_utf8(item.key) {
                                Ok(key) => key,
                                Err(error) => {
                                    return Some(Err(Error::InvalidPath(error.to_string())));
                                }
                            };
                            if mirror_ignored(&key, ignored.as_ref()) {
                                return None;
                            }
                            Some(
                                serde_json::from_slice(&value)
                                    .map(|value| Entry {
                                        seq: item.seq,
                                        key,
                                        value,
                                    })
                                    .map_err(Error::from),
                            )
                        }
                    }
                }
            })
            .boxed())
    }

    /// Collect sorted file entries. Prefer `entries_stream` for unbounded trees.
    pub async fn entries(&self, options: EntriesOptions) -> Result<Vec<Entry>> {
        self.entries_with_read_options(options, ReadOptions::default())
            .await
    }

    pub async fn entries_with_read_options(
        &self,
        options: EntriesOptions,
        read: ReadOptions,
    ) -> Result<Vec<Entry>> {
        self.entries_with_options(EntriesReadOptions {
            range: options,
            read,
            ..EntriesReadOptions::default()
        })
        .await
    }

    pub async fn entries_with_options(&self, options: EntriesReadOptions) -> Result<Vec<Entry>> {
        let mut stream = self.entries_stream_with_options(options).await?;
        let mut entries = Vec::new();
        while let Some(entry) = stream.next().await {
            entries.push(entry?);
        }
        Ok(entries)
    }

    /// Stream shallow file-tree changes against a previous Hyperdrive version.
    pub async fn diff_stream(
        &self,
        version: u64,
        folder: &str,
    ) -> Result<BoxStream<'static, Result<DiffEntry>>> {
        self.diff_stream_with_read_options(version, folder, ReadOptions::default())
            .await
    }

    pub async fn diff_stream_with_read_options(
        &self,
        version: u64,
        folder: &str,
        read: ReadOptions,
    ) -> Result<BoxStream<'static, Result<DiffEntry>>> {
        let folder = path::normalize(folder, true)?;
        let config = files_root_range(&folder);
        let db = self.db.with_read_options(core_read_options(read)).await?;
        let stream = db.create_diff_stream(version, config).await?;
        Ok(stream
            .map(|change| {
                let change = change?;
                Ok(DiffEntry {
                    left: change.left.map(decode_root_file_entry).transpose()?,
                    right: change.right.map(decode_root_file_entry).transpose()?,
                })
            })
            .boxed())
    }

    /// Collect shallow file-tree changes. Prefer `diff_stream` for large drives.
    pub async fn diff(&self, version: u64, folder: &str) -> Result<Vec<DiffEntry>> {
        self.diff_with_read_options(version, folder, ReadOptions::default())
            .await
    }

    pub async fn diff_with_read_options(
        &self,
        version: u64,
        folder: &str,
        read: ReadOptions,
    ) -> Result<Vec<DiffEntry>> {
        let mut stream = self
            .diff_stream_with_read_options(version, folder, read)
            .await?;
        let mut out = Vec::new();
        while let Some(change) = stream.next().await {
            out.push(change?);
        }
        Ok(out)
    }

    /// Clear every locally stored content block without deleting metadata entries.
    pub async fn clear_all(&self) -> Result<()> {
        let length = self.content.length().await?;
        if length != 0 {
            self.content.clear(0, length).await?;
        }
        Ok(())
    }

    /// Truncate metadata and content to a previous drive version.
    ///
    /// When `blobs` is `None`, the content length is derived from the metadata
    /// checkout exactly like JavaScript Hyperdrive.
    pub async fn truncate(&self, version: u64, blobs: Option<u64>) -> Result<()> {
        let metadata_length = self.metadata.length().await?;
        if version > metadata_length {
            return Err(Error::InvalidVersion(format!(
                "drive version {version} is ahead of metadata length {metadata_length}"
            )));
        }
        let blobs = match blobs {
            Some(length) => length,
            None => self.get_blobs_length_at(version).await?,
        };
        let content_length = self.content.length().await?;
        if blobs > content_length {
            return Err(Error::InvalidVersion(format!(
                "blob length {blobs} is ahead of content length {content_length}"
            )));
        }
        self.metadata.truncate(version, None).await?;
        self.content.truncate(blobs, None).await?;
        Ok(())
    }

    /// Purge both Hyperdrive cores from their backing storage.
    pub async fn purge(&self) -> Result<()> {
        if !self.owns_cores {
            return Err(Error::MainSessionRequired);
        }
        self.metadata.purge().await?;
        self.content.purge().await?;
        Ok(())
    }

    /// Check whether a file or all files below a folder are available locally.
    pub async fn has(&self, name: &str) -> Result<bool> {
        if !name.is_empty() && !name.ends_with('/') {
            let Some(entry) = self.entry(name, false).await? else {
                return Ok(false);
            };
            let Some(blob) = entry.value.blob else {
                return Ok(false);
            };
            return has_blob(&self.content, &blob).await;
        }

        let mut found = false;
        for entry in self.list(name, ListOptions::default()).await? {
            found = true;
            let Some(blob) = entry.value.blob else {
                continue;
            };
            if !has_blob(&self.content, &blob).await? {
                return Ok(false);
            }
        }
        Ok(found)
    }

    /// Watch metadata changes below a folder. Each event carries immutable
    /// current/previous drive checkouts, matching JavaScript Hyperdrive's watcher shape.
    pub fn watch(&self, folder: &str) -> Result<BoxStream<'static, Result<HyperdriveWatchEvent>>> {
        let folder = path::normalize(folder, true)?;
        let template = self.clone();
        Ok(self
            .db
            .watch_range(files_root_range(&folder))
            .map(move |event| {
                event
                    .map(|event| HyperdriveWatchEvent {
                        current: template.with_db(event.current),
                        previous: template.with_db(event.previous),
                    })
                    .map_err(Error::from)
            })
            .boxed())
    }

    /// Download a file or every blob below a folder. Metadata required to enumerate
    /// the request is resolved before the cancellable handle is returned.
    pub async fn download(&self, name: &str, options: ListOptions) -> Result<HyperdriveDownload> {
        self.download_with_options(
            name,
            ListReadOptions {
                recursive: options.recursive,
                ..ListReadOptions::default()
            },
        )
        .await
    }

    pub async fn download_with_options(
        &self,
        name: &str,
        options: ListReadOptions,
    ) -> Result<HyperdriveDownload> {
        let mut plans = Vec::new();
        if !name.is_empty()
            && !name.ends_with('/')
            && let Some(entry) = self
                .entry_with_options(
                    name,
                    EntryOptions {
                        follow: false,
                        read: options.read,
                    },
                )
                .await?
        {
            if let Some(blob) = entry.value.blob {
                plans.push(DownloadPlan::Blob(blob));
            }
            return Ok(self.make_download(plans));
        }
        for entry in self.list_with_options(name, options).await? {
            if let Some(blob) = entry.value.blob {
                plans.push(DownloadPlan::Blob(blob));
            }
        }
        Ok(self.make_download(plans))
    }

    /// Download blobs added or changed since `version` below `folder`.
    pub async fn download_diff(&self, version: u64, folder: &str) -> Result<HyperdriveDownload> {
        self.download_diff_with_options(version, folder, ReadOptions::default())
            .await
    }

    pub async fn download_diff_with_options(
        &self,
        version: u64,
        folder: &str,
        read: ReadOptions,
    ) -> Result<HyperdriveDownload> {
        let mut plans = Vec::new();
        for change in self.diff_with_read_options(version, folder, read).await? {
            let Some(entry) = change.left else { continue };
            let Some(blob) = entry.value.blob else {
                continue;
            };
            plans.push(DownloadPlan::Blob(blob));
        }
        Ok(self.make_download(plans))
    }

    /// Download explicit metadata/content Hypercore ranges.
    pub fn download_range(
        &self,
        db_ranges: impl IntoIterator<Item = DownloadOptions>,
        blob_ranges: impl IntoIterator<Item = DownloadOptions>,
    ) -> HyperdriveDownload {
        let plans = db_ranges
            .into_iter()
            .map(DownloadPlan::Metadata)
            .chain(blob_ranges.into_iter().map(DownloadPlan::Content))
            .collect();
        self.make_download(plans)
    }

    fn make_download(&self, plans: Vec<DownloadPlan>) -> HyperdriveDownload {
        HyperdriveDownload {
            metadata: self.metadata.clone(),
            content: self.content.clone(),
            plans,
            cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            current: std::sync::Arc::new(std::sync::Mutex::new(None)),
            run_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Mirror this drive into another Hyperdrive. The implementation follows
    /// `mirror-drive`: prune first, compare content before rewriting, preserve
    /// destination blob references for metadata-only changes, support atomic
    /// destination metadata batches, stream transformer pipelines, preload,
    /// and optional Rabin/Hyperblobs deduplication.
    pub async fn mirror(&self, out: &Hyperdrive, options: MirrorOptions) -> Result<MirrorReport> {
        let (report, _) = self.mirror_inner(out, options).await?;
        Ok(report)
    }

    /// Mirror and return the final transfer-progress snapshot in addition to
    /// the normal aggregate report. This is the snapshot-oriented Rust
    /// equivalent of `mirror-drive`'s live progress properties/monitor.
    pub async fn mirror_with_progress(
        &self,
        out: &Hyperdrive,
        mut options: MirrorOptions,
    ) -> Result<(MirrorReport, MirrorProgressSnapshot)> {
        options.progress = true;
        self.mirror_inner(out, options).await
    }

    async fn mirror_inner(
        &self,
        out: &Hyperdrive,
        options: MirrorOptions,
    ) -> Result<(MirrorReport, MirrorProgressSnapshot)> {
        if !out.writable().await {
            return Err(Error::MirrorDestinationReadOnly);
        }

        let prefixes = normalize_mirror_prefixes(&options.prefixes)?;
        let ignored = normalize_mirror_ignored(&options.ignore)?;
        let explicit = options
            .entries
            .as_ref()
            .map(|entries| {
                entries
                    .iter()
                    .map(|entry| path::resolve("/", entry))
                    .collect::<Result<Vec<_>>>()
            })
            .transpose()?;
        let batch = if options.batch && !options.dry_run {
            Some(out.batch().await?)
        } else {
            None
        };
        let mut report = MirrorReport::default();
        let mut progress = MirrorProgressTracker::new(self);
        let include_progress = options.progress || options.on_progress.is_some();
        if include_progress {
            emit_mirror_progress(&options, &mut progress, self).await;
        }

        let mut source_keys =
            mirror_candidate_keys(self, &prefixes, explicit.as_deref(), &ignored).await?;
        source_keys.sort();
        source_keys.dedup();

        if options.preload {
            let mut plans = Vec::new();
            let mut preload_blobs = Vec::new();
            for key in &source_keys {
                if options.filter.as_ref().is_some_and(|filter| !filter(key)) {
                    continue;
                }
                let Some(entry) = self.entry(key, false).await? else {
                    continue;
                };
                if let Some(blob) = entry.value.blob {
                    preload_blobs.push(blob.clone());
                    plans.push(DownloadPlan::Blob(blob));
                }
            }
            if !plans.is_empty() {
                let download = self.make_download(plans);
                let _ = download.done().await?;
            }
            let mut estimated_blocks = 0u64;
            for blob in &preload_blobs {
                estimated_blocks = estimated_blocks.saturating_add(blob.block_length);
                if blob.is_block_map() {
                    estimated_blocks =
                        estimated_blocks.saturating_add(
                            self.blob_block_entries(blob, nowait()).await?.len() as u64,
                        );
                }
            }
            progress.mark_preloaded(self, estimated_blocks);
            if include_progress {
                emit_mirror_progress(&options, &mut progress, self).await;
            }
        }

        if options.prune {
            let mut keys =
                mirror_candidate_keys(out, &prefixes, explicit.as_deref(), &ignored).await?;
            keys.sort();
            keys.dedup();
            for key in keys {
                if self.entry(&key, false).await?.is_some() {
                    continue;
                }
                let Some(dst_entry) = out.entry(&key, false).await? else {
                    continue;
                };
                let removed = out.entry_blob_byte_length(&dst_entry).await?;
                report.count.remove += 1;
                report.bytes_removed = report.bytes_removed.saturating_add(removed);
                emit_mirror_change(
                    &options,
                    MirrorChange {
                        operation: MirrorOperation::Remove,
                        key: key.clone(),
                        bytes_removed: removed,
                        bytes_added: 0,
                    },
                );
                if !options.dry_run {
                    if let Some(batch) = batch.as_ref() {
                        batch.delete(&key).await?;
                    } else {
                        out.delete(&key).await?;
                    }
                }
                if include_progress {
                    emit_mirror_progress(&options, &mut progress, self).await;
                }
            }
        }

        for key in source_keys {
            if options.filter.as_ref().is_some_and(|filter| !filter(&key)) {
                continue;
            }
            let Some(src_entry) = self.entry(&key, false).await? else {
                continue;
            };
            let dst_entry = if let Some(batch) = batch.as_ref() {
                batch.entry(&key, false).await?
            } else {
                out.entry(&key, false).await?
            };
            let dst_blob = dst_entry
                .as_ref()
                .and_then(|entry| entry.value.blob.as_ref())
                .cloned();
            report.count.files += 1;

            let sameness = if options.transformers.is_empty() {
                mirror_sameness(self, out, &src_entry, dst_entry.as_ref(), &options).await?
            } else {
                MirrorSameness::Different
            };
            if sameness == MirrorSameness::Same {
                if options.include_equals {
                    emit_mirror_change(
                        &options,
                        MirrorChange {
                            operation: MirrorOperation::Equal,
                            key,
                            bytes_removed: 0,
                            bytes_added: 0,
                        },
                    );
                }
                if include_progress {
                    emit_mirror_progress(&options, &mut progress, self).await;
                }
                continue;
            }

            let metadata_only = sameness == MirrorSameness::MetadataOnly && dst_entry.is_some();
            let removed = if metadata_only {
                0
            } else if let Some(entry) = dst_entry.as_ref() {
                out.entry_blob_byte_length(entry).await?
            } else {
                0
            };
            let added = if metadata_only {
                0
            } else {
                self.entry_blob_byte_length(&src_entry).await?
            };
            let operation = if dst_entry.is_some() {
                report.count.change += 1;
                MirrorOperation::Change
            } else {
                report.count.add += 1;
                MirrorOperation::Add
            };
            report.bytes_removed = report.bytes_removed.saturating_add(removed);
            report.bytes_added = report.bytes_added.saturating_add(added);
            emit_mirror_change(
                &options,
                MirrorChange {
                    operation,
                    key: key.clone(),
                    bytes_removed: removed,
                    bytes_added: added,
                },
            );
            if options.dry_run {
                if include_progress {
                    emit_mirror_progress(&options, &mut progress, self).await;
                }
                continue;
            }

            if let Some(linkname) = src_entry.value.linkname.as_deref() {
                if let Some(batch) = batch.as_ref() {
                    batch.symlink(&key, linkname, None).await?;
                } else {
                    out.symlink(&key, linkname, None).await?;
                }
                if include_progress {
                    emit_mirror_progress(&options, &mut progress, self).await;
                }
                continue;
            }

            if metadata_only {
                let mut value = src_entry.value.clone();
                value.blob = dst_blob;
                if let Some(batch) = batch.as_ref() {
                    batch.put_entry(&key, value).await?;
                } else {
                    out.put_entry(&key, value).await?;
                }
                if include_progress {
                    emit_mirror_progress(&options, &mut progress, self).await;
                }
                continue;
            }

            let mut input = self
                .create_read_stream(&key, ReadStreamOptions::default())
                .await?
                .ok_or(Error::BlockNotAvailable)?;
            for transformer in &options.transformers {
                input = transformer(&key, input)?;
            }
            let put_options = PutOptions {
                executable: src_entry.value.executable,
                metadata: src_entry.value.metadata.clone(),
            };

            if options.dedup || batch.is_some() {
                let blob = mirror_stream_to_blob(
                    out,
                    input,
                    if options.dedup {
                        dst_blob.as_ref()
                    } else {
                        None
                    },
                    options.dedup,
                )
                .await?;
                let value = FileValue::file(blob, put_options.executable, put_options.metadata);
                if let Some(batch) = batch.as_ref() {
                    batch.put_entry(&key, value).await?;
                } else {
                    out.put_entry(&key, value).await?;
                }
            } else {
                let mut writer = out.create_write_stream(&key, put_options).await?;
                while let Some(chunk) = input.next().await {
                    let chunk = chunk?;
                    writer.write(chunk.as_slice()).await?;
                }
                writer.finish().await?;
            }
            if include_progress {
                emit_mirror_progress(&options, &mut progress, self).await;
            }
        }

        if let Some(batch) = batch.as_ref() {
            batch.flush().await?;
        }
        progress.finished = true;
        let final_progress = emit_mirror_progress(&options, &mut progress, self).await;
        Ok((report, final_progress))
    }

    async fn entry_blob_byte_length(&self, entry: &Entry) -> Result<u64> {
        let Some(blob) = entry.value.blob.as_ref() else {
            return Ok(0);
        };
        blob_logical_byte_length(
            &self.content,
            blob,
            core_read_options(ReadOptions::default()),
        )
        .await
    }

    /// Start an atomic metadata batch. Blob blocks are appended eagerly, matching JS Hyperdrive.
    pub async fn batch(&self) -> Result<HyperdriveBatch> {
        Ok(HyperdriveBatch {
            parent: self.clone(),
            db: self.db.batch().await?,
            closed: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Create a view with an operation-local metadata policy for direct mutations.
    ///
    /// Mutations retain the same cores and content write lock. Explicit file
    /// reads continue to use their own ReadOptions; this does not change the
    /// original drive or close its cores when the view is dropped.
    pub async fn with_metadata_read_options(&self, options: ReadOptions) -> Result<Self> {
        let db = self
            .db
            .with_read_options(core_read_options(options))
            .await?;
        Ok(self.with_db(db))
    }

    fn with_db(&self, db: Hyperbee) -> Self {
        Self {
            db,
            metadata: self.metadata.clone(),
            content: self.content.clone(),
            key: self.key,
            content_key: self.content_key,
            base_path: self.base_path.clone(),
            content_write_lock: self.content_write_lock.clone(),
            monitors: self.monitors.clone(),
            owns_cores: false,
        }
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

    /// Put a complete buffer with Hyperblobs block-map/dedup controls. As in
    /// JavaScript `Hyperblobs.put`, complete buffers are fed to the writer in
    /// 64 KiB chunks even though incremental stream writes preserve caller
    /// chunk boundaries.
    pub async fn put_with_write_options(
        &self,
        name: impl Into<String>,
        bytes: &[u8],
        options: WriteOptions,
    ) -> Result<Entry> {
        let mut writer = self.create_write_stream_with_options(name, options).await?;
        for block in bytes.chunks(BLOB_BLOCK_SIZE) {
            writer.write(block).await?;
        }
        writer.finish().await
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
        self.get_with_options(name, ReadOptions::default()).await
    }

    /// Read a file with JavaScript Hyperdrive-compatible wait/timeout semantics.
    pub async fn get_with_options(
        &self,
        name: &str,
        options: ReadOptions,
    ) -> Result<Option<Vec<u8>>> {
        self.get_limited_with_options(name, usize::MAX, options)
            .await
    }

    /// Read a file while refusing to materialize more than `max_bytes`.
    ///
    /// The limit is checked against ordinary blob metadata before any content
    /// blocks are read. Block-map blobs validate their mapped logical length
    /// before allocating the output buffer.
    pub async fn get_limited(&self, name: &str, max_bytes: usize) -> Result<Option<Vec<u8>>> {
        self.get_limited_with_options(name, max_bytes, ReadOptions::default())
            .await
    }

    /// Accumulate a file's bytes with the read order, preflight limits and
    /// default wait policy of `get_limited`, without a whole-file buffer.
    ///
    /// Missing entries and entries without a blob return `None`. The synchronous
    /// callback receives each logical byte slice in order, including empty slices
    /// and repeated block-map references.
    /// A later read can still fail after earlier callbacks have run, so keep
    /// partial work in the accumulator when it must be discarded on failure.
    pub async fn fold_limited<T>(
        &self,
        name: &str,
        max_bytes: usize,
        initial: T,
        fold: impl FnMut(&mut T, &[u8]),
    ) -> Result<Option<T>> {
        let options = ReadOptions::default();
        let blob = {
            // Preserve the non-following entry lookup's read-option, namespace,
            // normalization and complete raw-value fetch order. All lookup and
            // decoder state is dropped before awaiting any content blocks.
            let db = self
                .db
                .with_read_options(core_read_options(options))
                .await?;
            let files = db.sub(FILES_PREFIX, PrefixedConfig::default());
            let name = path::normalize(name, false)?;
            let Some((_, Some(value))) = files.get(name.as_bytes()).await? else {
                return Ok(None);
            };
            file_blob::decode(&value)?
        };
        let Some(blob) = blob else {
            return Ok(None);
        };
        self.fold_blob_limited(
            &blob,
            max_bytes,
            core_read_options(options),
            |_| initial,
            fold,
        )
        .await
        .map(Some)
    }

    pub async fn get_limited_with_options(
        &self,
        name: &str,
        max_bytes: usize,
        options: ReadOptions,
    ) -> Result<Option<Vec<u8>>> {
        let Some(entry) = self
            .entry_with_options(
                name,
                EntryOptions {
                    follow: false,
                    read: options,
                },
            )
            .await?
        else {
            return Ok(None);
        };
        let Some(blob) = entry.value.blob else {
            return Ok(None);
        };
        self.get_blob_limited(&blob, max_bytes, core_read_options(options))
            .await
            .map(Some)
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
        self.get_range_with_options(name, start, end_inclusive, ReadOptions::default())
            .await
    }

    pub async fn get_range_with_options(
        &self,
        name: &str,
        start: u64,
        end_inclusive: Option<u64>,
        options: ReadOptions,
    ) -> Result<Option<Vec<u8>>> {
        let Some(entry) = self
            .entry_with_options(
                name,
                EntryOptions {
                    follow: false,
                    read: options,
                },
            )
            .await?
        else {
            return Ok(None);
        };
        let Some(blob) = entry.value.blob else {
            return Ok(None);
        };
        self.get_blob_range(&blob, start, end_inclusive, core_read_options(options))
            .await
            .map(Some)
    }

    pub async fn entry(&self, name: &str, follow: bool) -> Result<Option<Entry>> {
        self.entry_with_options(
            name,
            EntryOptions {
                follow,
                ..EntryOptions::default()
            },
        )
        .await
    }

    pub async fn entry_with_options(
        &self,
        name: &str,
        options: EntryOptions,
    ) -> Result<Option<Entry>> {
        let db = self
            .db
            .with_read_options(core_read_options(options.read))
            .await?;
        let files = db.sub(FILES_PREFIX, PrefixedConfig::default());
        if !options.follow {
            let name = path::normalize(name, false)?;
            return entry_normalized_from(&files, &name).await;
        }

        // Keep the fetch at the top of the loop, exactly like JavaScript
        // Hyperdrive. In particular, after resolving the 16th symlink target
        // JavaScript throws without fetching/validating a 17th node.
        let mut name = name.to_string();
        for _ in 0..16 {
            let normalized = path::normalize(&name, false)?;
            let Some(entry) = entry_normalized_from(&files, &normalized).await? else {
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
        self.list_with_options(
            folder,
            ListReadOptions {
                recursive: options.recursive,
                ..ListReadOptions::default()
            },
        )
        .await
    }

    /// List entries with operation-local wait/timeout and recursive ignore controls.
    pub async fn list_with_options(
        &self,
        folder: &str,
        options: ListReadOptions,
    ) -> Result<Vec<Entry>> {
        let db = self
            .db
            .with_read_options(core_read_options(options.read))
            .await?;
        let view = self.with_db(db);
        let folder = path::normalize(folder, true)?;
        let mut entries = if options.recursive {
            view.entries_under_matching(&folder, None, None).await?
        } else {
            // Reproduce `shallowReadStream`'s `peek(prefixRange(folder, prev))` cursor exactly.
            view.shallow_entries_under(&folder)
                .await?
                .into_iter()
                .map(|(_, entry)| entry)
                .collect()
        };
        if !options.ignore.is_empty() {
            let ignored = normalize_mirror_ignored(&options.ignore)?;
            entries.retain(|entry| !mirror_ignored(&entry.key, &ignored));
        }
        Ok(entries)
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
        self.readdir_with_options(folder, ReadOptions::default())
            .await
    }

    pub async fn readdir_with_options(
        &self,
        folder: &str,
        options: ReadOptions,
    ) -> Result<Vec<String>> {
        let db = self
            .db
            .with_read_options(core_read_options(options))
            .await?;
        let view = self.with_db(db);
        let folder = path::normalize(folder, true)?;
        view.shallow_names_under(&folder).await
    }

    pub async fn clear(&self, name: &str) -> Result<bool> {
        let Some(entry) = self.entry(name, false).await? else {
            return Ok(false);
        };
        let Some(blob) = entry.value.blob else {
            return Ok(false);
        };
        clear_blob(&self.content, &blob).await?;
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
        get_blobs_length_for(&self.db).await
    }

    /// Return the content-core length referenced by a historical metadata version.
    pub async fn get_blobs_length_at(&self, version: u64) -> Result<u64> {
        // JS `getBlobsLength(checkout)` treats a falsy zero as the current version.
        if version == 0 {
            return get_blobs_length_for(&self.db).await;
        }
        let checkout = self.db.checkout(version).await?;
        get_blobs_length_for(&checkout).await
    }

    async fn blob_block_entries(
        &self,
        id: &BlobId,
        read_options: CoreReadOptions,
    ) -> Result<Vec<(u64, u64)>> {
        validate_blob_id(id)?;
        if !id.is_block_map() {
            let end = id
                .block_offset
                .checked_add(id.block_length)
                .ok_or_else(|| Error::InvalidBlockMap("blob block range overflows u64".into()))?;
            let mut entries = Vec::with_capacity(
                usize::try_from(id.block_length)
                    .unwrap_or(usize::MAX)
                    .min(1 << 20),
            );
            for index in id.block_offset..end {
                let block = self
                    .content
                    .get_with_options(index, read_options.clone())
                    .await?
                    .ok_or(Error::BlockNotAvailable)?;
                entries.push((index, block.len() as u64));
            }
            return Ok(entries);
        }

        if id.block_length > MAX_MAP_BLOCKS {
            return Err(Error::InvalidBlockMap("block map is too large".into()));
        }
        let map_end = id
            .block_offset
            .checked_add(id.block_length)
            .ok_or_else(|| Error::InvalidBlockMap("block-map range overflows u64".into()))?;
        let mut entries = Vec::new();
        for map_index in id.block_offset..map_end {
            let buffer = self
                .content
                .get_with_options(map_index, read_options.clone())
                .await?
                .ok_or(Error::BlockNotAvailable)?;
            let mut cursor = 0usize;
            let count = decode_block_map_header(&buffer, &mut cursor)?;
            if entries.len().saturating_add(count as usize) > 0x10_0000 {
                return Err(Error::InvalidBlockMap(
                    "combined block map is too large".into(),
                ));
            }
            for _ in 0..count {
                entries.push((
                    decode_compact_uint(&buffer, &mut cursor)?,
                    decode_compact_uint(&buffer, &mut cursor)?,
                ));
            }
        }
        Ok(entries)
    }

    async fn blob_hashes(
        &self,
        id: &BlobId,
        read_options: CoreReadOptions,
    ) -> Result<HashMap<[u8; 32], u64>> {
        let mut hashes = HashMap::new();
        for (index, byte_length) in self.blob_block_entries(id, read_options.clone()).await? {
            let block = self
                .content
                .get_with_options(index, read_options.clone())
                .await?
                .ok_or(Error::BlockNotAvailable)?;
            let length = usize::try_from(byte_length)
                .map_err(|_| Error::InvalidBlockMap("block byteLength overflows usize".into()))?;
            if block.len() < length {
                return Err(Error::InvalidBlockMap(
                    "mapped block is shorter than its byteLength".into(),
                ));
            }
            // The hash identifies the whole stored block, not a mapped prefix of it.
            hashes.insert(crypto::hash_parts(&[&block]), index);
        }
        Ok(hashes)
    }

    async fn put_blob(&self, bytes: &[u8]) -> Result<BlobId> {
        let _guard = self.content_write_lock.lock().await;
        self.put_blob_locked(bytes).await
    }

    async fn put_blob_locked(&self, bytes: &[u8]) -> Result<BlobId> {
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

    async fn get_blob_range(
        &self,
        id: &BlobId,
        start: u64,
        end_inclusive: Option<u64>,
        read_options: CoreReadOptions,
    ) -> Result<Vec<u8>> {
        Ok(self
            .read_blob_range(
                id,
                start,
                BlobRangeEnd::Inclusive(end_inclusive),
                read_options,
            )
            .await?
            .unwrap_or_default())
    }

    async fn read_blob_range(
        &self,
        id: &BlobId,
        start: u64,
        end: BlobRangeEnd,
        read_options: CoreReadOptions,
    ) -> Result<Option<Vec<u8>>> {
        let requested_end = match end {
            BlobRangeEnd::Inclusive(value) => value.map(|last| last.saturating_add(1)),
            BlobRangeEnd::Length(length) => Some(
                start
                    .checked_add(u64::from(length))
                    .ok_or_else(|| Error::ResourceLimit("file read range overflowed".into()))?,
            ),
        };
        let position_only = matches!(end, BlobRangeEnd::Length(0));
        let bounded = matches!(end, BlobRangeEnd::Length(_));
        if bounded && !id.is_block_map() && start > id.byte_length {
            return Ok(None);
        }
        if position_only && (start == 0 || !id.is_block_map()) {
            return Ok(Some(Vec::new()));
        }
        validate_blob_id(id)?;
        if id.is_block_map() {
            if id.block_length > MAX_MAP_BLOCKS {
                return Err(Error::InvalidBlockMap("block map is too large".into()));
            }
            let eager_capacity = requested_end
                .map(|end| end.saturating_sub(start))
                .and_then(|length| usize::try_from(length).ok())
                .unwrap_or(BLOB_BLOCK_SIZE * 16)
                .min(BLOB_BLOCK_SIZE * 16);
            let mut output = Vec::with_capacity(eager_capacity);
            let mut logical_offset = 0u64;
            let mut entry_count = 0u64;
            let map_end = id
                .block_offset
                .checked_add(id.block_length)
                .ok_or_else(|| Error::InvalidBlockMap("block-map range overflows u64".into()))?;
            'map_blocks: for map_index in id.block_offset..map_end {
                // A length-bounded read is satisfied at the end of a map as
                // well as inside it. A following map can be unavailable locally.
                if bounded && requested_end.is_some_and(|limit| logical_offset >= limit) {
                    break;
                }
                let buffer = self
                    .content
                    .get_with_options(map_index, read_options.clone())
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
                    let block_end = logical_offset.checked_add(byte_length).ok_or_else(|| {
                        Error::InvalidBlockMap("mapped blob byteLength overflows u64".into())
                    })?;
                    if position_only && block_end >= start {
                        return Ok(Some(output));
                    }
                    if block_end <= start || (bounded && byte_length == 0) {
                        logical_offset = block_end;
                        continue;
                    }
                    let block = self
                        .content
                        .get_with_options(mapped_index, read_options.clone())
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
                    let from = usize::try_from(start.saturating_sub(logical_offset))
                        .map_err(|_| Error::InvalidBlockMap("range offset exceeds usize".into()))?;
                    let effective_end = requested_end.unwrap_or(u64::MAX);
                    let to = usize::try_from((effective_end - logical_offset).min(byte_length))
                        .map_err(|_| Error::InvalidBlockMap("range offset exceeds usize".into()))?;
                    // Reversed ranges are empty; keep later map validation in order.
                    if from < to {
                        output.extend_from_slice(&block[from..to]);
                    }
                    logical_offset = block_end;
                }
            }
            return Ok((start <= logical_offset).then_some(output));
        }

        let logical_length = id.byte_length;
        if start > logical_length {
            return Ok(None);
        }
        let end = requested_end.unwrap_or(logical_length).min(logical_length);
        if start >= end {
            return Ok(Some(Vec::new()));
        }
        let capacity = usize::try_from(end - start)
            .map_err(|_| Error::ResourceLimit("requested range exceeds usize".into()))?;
        let mut output = Vec::with_capacity(capacity.min(BLOB_BLOCK_SIZE * 16));
        let absolute_start = id
            .byte_offset
            .checked_add(start)
            .ok_or_else(|| Error::InvalidBlockMap("blob byte offset overflows u64".into()))?;
        let Some((mut index, mut relative_offset)) = self
            .content
            .seek_with_options(absolute_start, read_options.clone())
            .await?
        else {
            return Err(Error::BlockNotAvailable);
        };
        let block_end = id
            .block_offset
            .checked_add(id.block_length)
            .ok_or_else(|| Error::InvalidBlockMap("blob block range overflows u64".into()))?;
        if index < id.block_offset || index >= block_end {
            return Err(Error::InvalidBlockMap(
                "blob byteOffset does not point inside its block range".into(),
            ));
        }
        let mut remaining = capacity;
        while remaining != 0 && index < block_end {
            let block = self
                .content
                .get_with_options(index, read_options.clone())
                .await?
                .ok_or(Error::BlockNotAvailable)?;
            let from = usize::try_from(relative_offset)
                .map_err(|_| Error::InvalidBlockMap("range offset exceeds usize".into()))?;
            if from > block.len() {
                return Err(Error::InvalidBlockMap(
                    "blob byteOffset exceeds content block length".into(),
                ));
            }
            let take = remaining.min(block.len() - from);
            output.extend_from_slice(&block[from..from + take]);
            remaining -= take;
            relative_offset = 0;
            index += 1;
        }
        if remaining != 0 {
            return Err(Error::InvalidBlockMap(
                "blob block range is shorter than declared byteLength".into(),
            ));
        }
        Ok(Some(output))
    }

    async fn get_blob_limited(
        &self,
        id: &BlobId,
        max_bytes: usize,
        read_options: CoreReadOptions,
    ) -> Result<Vec<u8>> {
        self.fold_blob_limited(
            id,
            max_bytes,
            read_options,
            |capacity| {
                let eager_capacity = BLOB_BLOCK_SIZE.checked_mul(16).unwrap_or(BLOB_BLOCK_SIZE);
                Vec::with_capacity(capacity.min(eager_capacity))
            },
            |output, bytes| output.extend_from_slice(bytes),
        )
        .await
    }

    async fn fold_blob_limited<T>(
        &self,
        id: &BlobId,
        max_bytes: usize,
        read_options: CoreReadOptions,
        initialize: impl FnOnce(usize) -> T,
        mut fold: impl FnMut(&mut T, &[u8]),
    ) -> Result<T> {
        validate_blob_id(id)?;
        let max_bytes_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
        if !id.is_block_map() && id.byte_length > max_bytes_u64 {
            return Err(Error::ResourceLimit(format!(
                "blob byteLength {} exceeds {max_bytes} bytes",
                id.byte_length
            )));
        }
        if id.is_block_map() {
            if id.block_length > MAX_MAP_BLOCKS {
                return Err(Error::InvalidBlockMap("block map is too large".into()));
            }
            let map_end = id
                .block_offset
                .checked_add(id.block_length)
                .ok_or_else(|| Error::InvalidBlockMap("block-map range overflows u64".into()))?;
            let mut mapped_length = 0u64;
            let mut entry_count = 0u64;
            for map_index in id.block_offset..map_end {
                let buffer = self
                    .content
                    .get_with_options(map_index, read_options.clone())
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
            let mut output = initialize(capacity);
            // Reread map blocks in the established order. Their live contents
            // and any second-read errors remain observable after preflight.
            for map_index in id.block_offset..map_end {
                let buffer = self
                    .content
                    .get_with_options(map_index, read_options.clone())
                    .await?
                    .ok_or(Error::BlockNotAvailable)?;
                let mut cursor = 0usize;
                let count = decode_block_map_header(&buffer, &mut cursor)?;
                for _ in 0..count {
                    let mapped_index = decode_compact_uint(&buffer, &mut cursor)?;
                    let byte_length = decode_compact_uint(&buffer, &mut cursor)?;
                    let block = self
                        .content
                        .get_with_options(mapped_index, read_options.clone())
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
                    fold(&mut output, &block[..length]);
                }
            }
            return Ok(output);
        }

        let expected = usize::try_from(id.byte_length)
            .map_err(|_| Error::InvalidBlockMap("blob byteLength overflows usize".into()))?;
        let mut output = initialize(expected);
        let mut length = 0usize;
        let end = id
            .block_offset
            .checked_add(id.block_length)
            .ok_or_else(|| Error::InvalidBlockMap("blob block range overflows u64".into()))?;
        for index in id.block_offset..end {
            if length == expected {
                break;
            }
            let block = self
                .content
                .get_with_options(index, read_options.clone())
                .await?
                .ok_or(Error::BlockNotAvailable)?;
            let remaining = expected - length;
            let bytes = &block[..remaining.min(block.len())];
            fold(&mut output, bytes);
            length += bytes.len();
        }
        if length != expected {
            return Err(Error::InvalidBlockMap(format!(
                "blob contains {length} bytes but metadata declares {expected}"
            )));
        }
        Ok(output)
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
        self.projected_entries_under_matching(folder, key_prefix, max_entries, |entry| entry)
            .await
    }

    // Project only after decoding each complete entry, so collectors retain the
    // same traversal, limits and error order without retaining unwanted values.
    async fn projected_entries_under_matching<T>(
        &self,
        folder: &str,
        key_prefix: Option<&str>,
        max_entries: Option<usize>,
        mut project: impl FnMut(Entry) -> T,
    ) -> Result<Vec<T>> {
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
            entries.push(project(Entry {
                seq: item.seq,
                key,
                value: serde_json::from_slice(&value)?,
            }));
        }
        Ok(entries)
    }

    fn files(&self) -> hyperbee::prefixed::Prefixed {
        self.db.sub(FILES_PREFIX, PrefixedConfig::default())
    }
}

impl HyperdriveWriteStream {
    /// Append bytes to this file. JavaScript Hyperblobs preserves every
    /// non-empty `write(data)` as one logical block. With block maps enabled,
    /// duplicate blocks can point at an existing content index instead.
    pub async fn write(&mut self, bytes: &[u8]) -> Result<()> {
        let next_byte_length = self
            .byte_length
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| Error::ResourceLimit("streamed file length overflows u64".into()))?;
        if bytes.is_empty() {
            return Ok(());
        }

        if self.block_map {
            let byte_length = bytes.len() as u64;
            let hash = crypto::hash_parts(&[bytes]);
            if self.dedup
                && let Some(&index) = self.hashes.get(&hash)
            {
                self.map_entries.push((index, byte_length));
                self.byte_length = next_byte_length;
                return Ok(());
            }

            let index = self.next_block_index;
            self.drive.content.append(bytes).await?;
            self.next_block_index = self
                .next_block_index
                .checked_add(1)
                .ok_or_else(|| Error::ResourceLimit("content block index overflows u64".into()))?;
            self.map_entries.push((index, byte_length));
            if self.dedup {
                self.hashes.insert(hash, index);
            }
            self.byte_length = next_byte_length;
            return Ok(());
        }

        self.drive.content.append(bytes).await?;
        self.block_length = self
            .block_length
            .checked_add(1)
            .ok_or_else(|| Error::ResourceLimit("stream block count overflows u64".into()))?;
        self.next_block_index = self
            .next_block_index
            .checked_add(1)
            .ok_or_else(|| Error::ResourceLimit("content block index overflows u64".into()))?;
        self.byte_length = next_byte_length;
        Ok(())
    }

    /// Publish metadata for all content blocks appended by this writer.
    pub async fn finish(mut self) -> Result<Entry> {
        let blob = if self.block_map {
            let info = self.drive.content.info().await?;
            let block_offset = info.length;
            let byte_offset = u64::try_from(info.byte_length)
                .map_err(|_| Error::InvalidBlockMap("negative content byte length".into()))?;
            let map_blocks = encode_block_map(&self.map_entries)?;
            if !map_blocks.is_empty() {
                self.drive.content.append_batch(&map_blocks).await?;
            }
            let map_byte_length = map_blocks.iter().try_fold(0u64, |sum, block| {
                sum.checked_add(block.len() as u64).ok_or_else(|| {
                    Error::ResourceLimit("block map byte length overflows u64".into())
                })
            })?;
            BlobId {
                block_offset,
                block_length: map_blocks.len() as u64,
                byte_offset,
                byte_length: map_byte_length,
                block_map: Some(true),
            }
        } else {
            BlobId {
                block_offset: self.block_offset,
                block_length: self.block_length,
                byte_offset: self.byte_offset,
                byte_length: self.byte_length,
                block_map: None,
            }
        };
        self.drive
            .put_entry(
                &self.name,
                FileValue::file(blob, self.options.executable, self.options.metadata.take()),
            )
            .await
    }

    /// Abort before publishing metadata. Already appended content blocks remain
    /// unreachable, matching interrupted JavaScript Hyperblobs writes.
    pub fn abort(self) {}
}

impl HyperdriveDownload {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Wait for all requested data to become locally available.
    /// Returns `false` when the download was cancelled.
    pub async fn done(&self) -> Result<bool> {
        let _run = self.run_lock.lock().await;
        for plan in &self.plans {
            if self.is_cancelled() {
                return Ok(false);
            }
            let complete = match plan {
                DownloadPlan::Metadata(options) => {
                    self.run_core_download(self.metadata.download(options.clone()))
                        .await?
                }
                DownloadPlan::Content(options) => {
                    self.run_core_download(self.content.download(options.clone()))
                        .await?
                }
                DownloadPlan::Blob(blob) => self.download_blob(blob).await?,
            };
            if !complete {
                return Ok(false);
            }
        }
        Ok(!self.is_cancelled())
    }

    /// Cancel this download and wake the currently active Hypercore range.
    pub fn destroy(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(download) = self
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
        {
            download.destroy();
        }
    }

    pub fn cancel(&self) {
        self.destroy();
    }

    async fn run_core_download(&self, download: CoreDownload) -> Result<bool> {
        if self.is_cancelled() {
            return Ok(false);
        }
        {
            let mut current = self
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *current = Some(download.clone());
        }
        if self.is_cancelled() {
            download.destroy();
        }
        let result = download.done().await;
        self.current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        Ok(result? && !self.is_cancelled())
    }

    async fn download_blob(&self, blob: &BlobId) -> Result<bool> {
        validate_blob_id(blob)?;
        if blob.block_length == 0 {
            return Ok(true);
        }
        if !blob.is_block_map() {
            return self
                .run_core_download(self.content.download(DownloadOptions {
                    start: blob.block_offset,
                    length: Some(blob.block_length),
                    ..DownloadOptions::default()
                }))
                .await;
        }

        if blob.block_length > MAX_MAP_BLOCKS {
            return Err(Error::InvalidBlockMap("block map is too large".into()));
        }
        if !self
            .run_core_download(self.content.download(DownloadOptions {
                start: blob.block_offset,
                length: Some(blob.block_length),
                ..DownloadOptions::default()
            }))
            .await?
        {
            return Ok(false);
        }

        let map_end = blob
            .block_offset
            .checked_add(blob.block_length)
            .ok_or_else(|| Error::InvalidBlockMap("block-map range overflows u64".into()))?;
        let mut mapped = Vec::new();
        let mut total = 0u64;
        for index in blob.block_offset..map_end {
            let buffer = self
                .content
                .get_with_options(index, nowait())
                .await?
                .ok_or(Error::BlockNotAvailable)?;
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
                let _byte_length = decode_compact_uint(&buffer, &mut cursor)?;
                mapped.push(mapped_index);
            }
        }
        if mapped.is_empty() {
            return Ok(true);
        }
        self.run_core_download(self.content.download(DownloadOptions {
            blocks: Some(mapped),
            ..DownloadOptions::default()
        }))
        .await
    }
}

impl HyperdriveBatch {
    fn ensure_open(&self) -> Result<()> {
        if self.closed.load(std::sync::atomic::Ordering::Acquire) {
            Err(Error::BatchClosed)
        } else {
            Ok(())
        }
    }

    pub async fn put(&self, name: &str, bytes: &[u8], options: PutOptions) -> Result<Entry> {
        self.ensure_open()?;
        // Hyperdrive writes Hyperblobs first. Failed path validation therefore
        // intentionally leaves unreachable content blocks, like the JS implementation.
        let blob = self.parent.put_blob(bytes).await?;
        let name = path::normalize(name, false)?;
        let value = FileValue::file(blob, options.executable, options.metadata);
        let encoded = serde_json::to_vec(&value)?;
        let key = root_file_key(&name);
        let (_, seq) = self.db.put(&key, Some(&encoded)).await?;
        Ok(Entry {
            seq,
            key: name,
            value,
        })
    }

    pub async fn put_entry(&self, name: &str, value: FileValue) -> Result<Entry> {
        self.ensure_open()?;
        let name = path::normalize(name, false)?;
        let encoded = serde_json::to_vec(&value)?;
        let key = root_file_key(&name);
        let (_, seq) = self.db.put(&key, Some(&encoded)).await?;
        Ok(Entry {
            seq,
            key: name,
            value,
        })
    }

    pub async fn get(&self, name: &str) -> Result<Option<Vec<u8>>> {
        self.ensure_open()?;
        let Some(entry) = self.entry(name, false).await? else {
            return Ok(None);
        };
        let Some(blob) = entry.value.blob else {
            return Ok(None);
        };
        self.parent
            .get_blob_limited(&blob, usize::MAX, core_read_options(ReadOptions::default()))
            .await
            .map(Some)
    }

    pub async fn entry(&self, name: &str, follow: bool) -> Result<Option<Entry>> {
        self.ensure_open()?;
        if !follow {
            let normalized = path::normalize(name, false)?;
            return self.entry_normalized(&normalized).await;
        }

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
        self.ensure_open()?;
        let name = path::normalize(name, false)?;
        Ok(self.db.del(&root_file_key(&name)).await?.is_some())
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

    pub async fn entries(&self, options: EntriesOptions) -> Result<Vec<Entry>> {
        self.ensure_open()?;
        let mut stream = self
            .db
            .create_read_stream(root_entries_traverse_config(&options))
            .await?;
        let mut entries = Vec::new();
        while let Some(item) = stream.next().await {
            let item = item?;
            if let Some(entry) = decode_root_file_entry_optional(item)? {
                entries.push(entry);
            }
        }
        Ok(entries)
    }

    pub async fn list(&self, folder: &str, options: ListOptions) -> Result<Vec<Entry>> {
        self.ensure_open()?;
        let folder = path::normalize(folder, true)?;
        let prefix = format!("{folder}/");
        let all = self.entries(EntriesOptions::default()).await?;
        if options.recursive {
            return Ok(all
                .into_iter()
                .filter(|entry| entry.key.starts_with(&prefix))
                .collect());
        }

        let mut out = Vec::new();
        let mut previous_child: Option<String> = None;
        for entry in all
            .into_iter()
            .filter(|entry| entry.key.starts_with(&prefix))
        {
            let rest = &entry.key[prefix.len()..];
            let child = rest.split('/').next().unwrap_or(rest);
            if previous_child.as_deref() == Some(child) {
                continue;
            }
            previous_child = Some(child.to_string());
            out.push(entry);
        }
        Ok(out)
    }

    pub async fn clear(&self, name: &str) -> Result<bool> {
        self.ensure_open()?;
        let Some(entry) = self.entry(name, false).await? else {
            return Ok(false);
        };
        let Some(blob) = entry.value.blob else {
            return Ok(false);
        };
        clear_blob(&self.parent.content, &blob).await?;
        Ok(true)
    }

    /// Commit the atomic metadata batch and close it, matching `drive.batch().flush()`.
    pub async fn flush(&self) -> Result<()> {
        self.ensure_open()?;
        self.db.flush().await?;
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    /// Abort pending metadata changes. Already appended blob blocks remain as unreachable data.
    pub async fn close(&self) -> Result<()> {
        if self.closed.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return Ok(());
        }
        self.db.close().await?;
        Ok(())
    }

    async fn entry_normalized(&self, name: &str) -> Result<Option<Entry>> {
        let Some(item) = self.db.get(&root_file_key(name)).await? else {
            return Ok(None);
        };
        let Some(value) = item.value else {
            return Ok(None);
        };
        Ok(Some(Entry {
            seq: item.seq,
            key: name.to_string(),
            value: serde_json::from_slice(&value)?,
        }))
    }
}

struct MirrorProgressTracker {
    baseline: MonitorCounters,
    last_sample: Instant,
    last_upload_bytes: u64,
    last_download_bytes: u64,
    downloaded_blocks_estimate: u64,
    preloaded: bool,
    finished: bool,
}

impl MirrorProgressTracker {
    fn new(src: &Hyperdrive) -> Self {
        Self {
            baseline: src.content.replication_transfer_stats().into(),
            last_sample: Instant::now(),
            last_upload_bytes: 0,
            last_download_bytes: 0,
            downloaded_blocks_estimate: 0,
            preloaded: false,
            finished: false,
        }
    }

    fn counters(&self, src: &Hyperdrive) -> MonitorCounters {
        let current: MonitorCounters = src.content.replication_transfer_stats().into();
        MonitorCounters {
            upload_blocks: current
                .upload_blocks
                .saturating_sub(self.baseline.upload_blocks),
            upload_bytes: current
                .upload_bytes
                .saturating_sub(self.baseline.upload_bytes),
            download_blocks: current
                .download_blocks
                .saturating_sub(self.baseline.download_blocks),
            download_bytes: current
                .download_bytes
                .saturating_sub(self.baseline.download_bytes),
        }
    }

    fn mark_preloaded(&mut self, src: &Hyperdrive, estimated_blocks: u64) {
        let counters = self.counters(src);
        self.downloaded_blocks_estimate = estimated_blocks.max(counters.download_blocks);
        self.preloaded = true;
    }

    async fn snapshot(&mut self, src: &Hyperdrive) -> MirrorProgressSnapshot {
        let counters = self.counters(src);
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_sample).as_secs_f64();
        let upload_speed = if elapsed > 0.0 {
            counters.upload_bytes.saturating_sub(self.last_upload_bytes) as f64 / elapsed
        } else {
            0.0
        };
        let download_speed = if elapsed > 0.0 {
            counters
                .download_bytes
                .saturating_sub(self.last_download_bytes) as f64
                / elapsed
        } else {
            0.0
        };
        self.last_sample = now;
        self.last_upload_bytes = counters.upload_bytes;
        self.last_download_bytes = counters.download_bytes;
        let download_progress = if self.finished {
            1.0
        } else if self.downloaded_blocks_estimate == 0 {
            0.0
        } else {
            (counters.download_blocks as f64 / self.downloaded_blocks_estimate as f64).min(0.99)
        };
        MirrorProgressSnapshot {
            preloaded: self.preloaded,
            finished: self.finished,
            peers: src.metadata.replication_stats().await.peers,
            downloaded_bytes: counters.download_bytes,
            downloaded_blocks: counters.download_blocks,
            download_speed,
            download_progress,
            uploaded_bytes: counters.upload_bytes,
            uploaded_blocks: counters.upload_blocks,
            upload_speed,
        }
    }
}

const RABIN_WINDOW_SIZE: usize = 64;
const RABIN_POLYNOMIAL: u64 = 0x3DA3358B4DC173;
const RABIN_POLYNOMIAL_SHIFT: u32 = 45;
const RABIN_MIN_SIZE: usize = 512 * 1024;
const RABIN_MAX_SIZE: usize = 8 * 1024 * 1024;
const RABIN_FINGERPRINT_MASK: u64 = (1 << 20) - 1;

static RABIN_TABLES: RabinTables = RabinTables::new();

struct RabinTables {
    mod_table: [u64; 256],
    out_table: [u64; 256],
}

impl RabinTables {
    const fn degree(value: u64) -> i32 {
        if value == 0 {
            -1
        } else {
            63 - value.leading_zeros() as i32
        }
    }

    const fn modulo(mut value: u64) -> u64 {
        let polynomial_degree = Self::degree(RABIN_POLYNOMIAL);
        while Self::degree(value) >= polynomial_degree {
            let shift = (Self::degree(value) - polynomial_degree) as u32;
            value ^= RABIN_POLYNOMIAL << shift;
        }
        value
    }

    const fn append_byte_slow(hash: u64, byte: u8) -> u64 {
        Self::modulo((hash << 8) | byte as u64)
    }

    const fn new() -> Self {
        let mut tables = Self {
            mod_table: [0; 256],
            out_table: [0; 256],
        };
        let mut byte = 0;
        while byte < tables.out_table.len() {
            let mut hash = Self::append_byte_slow(0, byte as u8);
            let mut remaining = RABIN_WINDOW_SIZE - 1;
            while remaining > 0 {
                hash = Self::append_byte_slow(hash, 0);
                remaining -= 1;
            }
            tables.out_table[byte] = hash;
            let high = (byte as u64) << 53;
            tables.mod_table[byte] = Self::modulo(high) | high;
            byte += 1;
        }
        tables
    }
}

struct RabinChunker {
    window: [u8; RABIN_WINDOW_SIZE],
    wpos: usize,
    digest: u64,
    count: usize,
}

impl RabinChunker {
    fn new() -> Self {
        let mut chunker = Self {
            window: [0; RABIN_WINDOW_SIZE],
            wpos: 0,
            digest: 0,
            count: 0,
        };
        chunker.reset();
        chunker
    }

    fn append(&mut self, byte: u8) {
        let index = (self.digest >> RABIN_POLYNOMIAL_SHIFT) as u8;
        self.digest = (self.digest << 8) | u64::from(byte);
        self.digest ^= RABIN_TABLES.mod_table[index as usize];
    }

    fn slide(&mut self, byte: u8) {
        let outgoing = self.window[self.wpos];
        self.window[self.wpos] = byte;
        self.digest ^= RABIN_TABLES.out_table[outgoing as usize];
        self.wpos = (self.wpos + 1) % RABIN_WINDOW_SIZE;
        self.append(byte);
    }

    fn reset(&mut self) {
        self.window.fill(0);
        self.wpos = 0;
        self.digest = 0;
        self.count = 0;
        self.slide(1);
    }

    fn scan_until_boundary(&mut self, bytes: &[u8]) -> (usize, bool) {
        // Only the final window of bytes contributes to the first eligible fingerprint.
        let skipped = bytes
            .len()
            .min((RABIN_MIN_SIZE - RABIN_WINDOW_SIZE).saturating_sub(self.count));
        self.count += skipped;
        for (index, &byte) in bytes[skipped..].iter().enumerate() {
            self.count += 1;
            self.slide(byte);
            let boundary = (self.count >= RABIN_MIN_SIZE
                && (self.digest & RABIN_FINGERPRINT_MASK) == 0)
                || self.count >= RABIN_MAX_SIZE;
            if boundary {
                self.reset();
                return (skipped + index + 1, true);
            }
        }
        (bytes.len(), false)
    }

    #[cfg(test)]
    fn push_byte(&mut self, byte: u8) -> bool {
        self.scan_until_boundary(std::slice::from_ref(&byte)).1
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MirrorSameness {
    Same,
    MetadataOnly,
    Different,
}

fn emit_mirror_change(options: &MirrorOptions, change: MirrorChange) {
    if let Some(callback) = options.on_change.as_ref() {
        callback(&change);
    }
}

async fn emit_mirror_progress(
    options: &MirrorOptions,
    tracker: &mut MirrorProgressTracker,
    src: &Hyperdrive,
) -> MirrorProgressSnapshot {
    let snapshot = tracker.snapshot(src).await;
    if let Some(callback) = options.on_progress.as_ref() {
        callback(&snapshot);
    }
    snapshot
}

fn normalize_mirror_prefixes(prefixes: &[String]) -> Result<Vec<String>> {
    if prefixes.is_empty() {
        return Ok(vec!["/".to_string()]);
    }
    prefixes
        .iter()
        .map(|prefix| path::resolve("/", prefix))
        .collect()
}

fn normalize_mirror_ignored(ignore: &[String]) -> Result<Vec<String>> {
    ignore.iter().map(|path| path::resolve("/", path)).collect()
}

fn mirror_ignored(key: &str, ignored: &[String]) -> bool {
    ignored.iter().any(|path| {
        path == "/"
            || key == path
            || key
                .strip_prefix(path)
                .is_some_and(|tail| tail.starts_with('/'))
    })
}

async fn mirror_candidate_keys(
    drive: &Hyperdrive,
    prefixes: &[String],
    explicit: Option<&[String]>,
    ignored: &[String],
) -> Result<Vec<String>> {
    if let Some(explicit) = explicit {
        // `mirror-drive`'s explicit `entries` option bypasses list-level ignore.
        return Ok(explicit.to_vec());
    }
    let mut keys = Vec::new();
    for prefix in prefixes {
        let folder = if prefix == "/" { "" } else { prefix.as_str() };
        // Match list's default read view and normalization before traversal.
        let listed = {
            let db = drive
                .db
                .with_read_options(core_read_options(ReadOptions::default()))
                .await?;
            let view = drive.with_db(db);
            let folder = path::normalize(folder, true)?;
            view.projected_entries_under_matching(&folder, None, None, |entry| entry.key)
                .await?
        };
        for key in listed {
            if !mirror_ignored(&key, ignored) {
                keys.push(key);
            }
        }
        // `mirror-drive` checks an exact non-root prefix after the ignored list
        // traversal, so the prefix entry itself is not filtered by `ignore`.
        if prefix != "/" && drive.entry(prefix, false).await?.is_some() {
            keys.push(prefix.clone());
        }
    }
    Ok(keys)
}

async fn mirror_sameness(
    src: &Hyperdrive,
    dst: &Hyperdrive,
    src_entry: &Entry,
    dst_entry: Option<&Entry>,
    options: &MirrorOptions,
) -> Result<MirrorSameness> {
    let Some(dst_entry) = dst_entry else {
        return Ok(MirrorSameness::Different);
    };
    if src_entry.value.linkname.is_some() || dst_entry.value.linkname.is_some() {
        return Ok(if src_entry.value.linkname == dst_entry.value.linkname {
            MirrorSameness::Same
        } else {
            MirrorSameness::Different
        });
    }
    match (&src_entry.value.blob, &dst_entry.value.blob) {
        (None, None) => {}
        (Some(src_blob), Some(dst_blob)) => {
            if !src_blob.is_block_map()
                && !dst_blob.is_block_map()
                && src_blob.byte_length != dst_blob.byte_length
            {
                return Ok(MirrorSameness::Different);
            }
        }
        _ => return Ok(MirrorSameness::Different),
    }

    if !mirror_file_contents_equal(src, dst, &src_entry.key, &dst_entry.key).await? {
        return Ok(MirrorSameness::Different);
    }
    let executable_equal = src_entry.value.executable == dst_entry.value.executable;
    let metadata_equal = options.metadata_equals.as_ref().map_or_else(
        || src_entry.value.metadata == dst_entry.value.metadata,
        |equals| {
            equals(
                src_entry.value.metadata.as_ref(),
                dst_entry.value.metadata.as_ref(),
            )
        },
    );
    Ok(if executable_equal && metadata_equal {
        MirrorSameness::Same
    } else {
        MirrorSameness::MetadataOnly
    })
}

async fn mirror_file_contents_equal(
    src: &Hyperdrive,
    dst: &Hyperdrive,
    src_key: &str,
    dst_key: &str,
) -> Result<bool> {
    let Some(mut left) = src
        .create_read_stream(src_key, ReadStreamOptions::default())
        .await?
    else {
        return Ok(false);
    };
    let Some(mut right) = dst
        .create_read_stream(dst_key, ReadStreamOptions::default())
        .await?
    else {
        return Ok(false);
    };
    loop {
        match (left.next().await, right.next().await) {
            (None, None) => return Ok(true),
            (Some(left), Some(right)) => {
                if left? != right? {
                    return Ok(false);
                }
            }
            (Some(left), None) => {
                left?;
                return Ok(false);
            }
            (None, Some(right)) => {
                right?;
                return Ok(false);
            }
        }
    }
}

async fn mirror_stream_to_blob(
    drive: &Hyperdrive,
    mut input: BoxStream<'static, Result<Vec<u8>>>,
    dedup_against: Option<&BlobId>,
    dedup: bool,
) -> Result<BlobId> {
    let mut hashes = if dedup {
        if let Some(blob) = dedup_against {
            drive.blob_hashes(blob, CoreReadOptions::default()).await?
        } else {
            HashMap::new()
        }
    } else {
        HashMap::new()
    };

    let _guard = drive.content_write_lock.clone().lock_owned().await;
    let info = drive.content.info().await?;
    if !dedup {
        let block_offset = info.length;
        let byte_offset = u64::try_from(info.byte_length)
            .map_err(|_| Error::InvalidBlockMap("negative content byte length".into()))?;
        let mut block_length = 0u64;
        let mut byte_length = 0u64;
        while let Some(chunk) = input.next().await {
            let bytes = chunk?;
            byte_length = byte_length
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| Error::ResourceLimit("mirrored file length overflows u64".into()))?;
            if bytes.is_empty() {
                continue;
            }
            drive.content.append(&bytes).await?;
            block_length = block_length
                .checked_add(1)
                .ok_or_else(|| Error::ResourceLimit("mirror block count overflows u64".into()))?;
        }
        return Ok(BlobId {
            block_offset,
            block_length,
            byte_offset,
            byte_length,
            block_map: None,
        });
    }

    let mut next_block_index = info.length;
    let mut map_entries = Vec::new();
    let mut rabin = RabinChunker::new();
    let mut pending = Vec::new();
    while let Some(chunk) = input.next().await {
        let bytes = chunk?;
        let mut remaining = bytes.as_slice();
        while !remaining.is_empty() {
            let (consumed, boundary) = rabin.scan_until_boundary(remaining);
            extend_rabin_chunk(&mut pending, &remaining[..consumed]);
            if boundary {
                mirror_append_dedup_chunk(
                    drive,
                    &pending,
                    &mut hashes,
                    &mut map_entries,
                    &mut next_block_index,
                )
                .await?;
                pending.clear();
            }
            remaining = &remaining[consumed..];
        }
    }
    if !pending.is_empty() {
        mirror_append_dedup_chunk(
            drive,
            &pending,
            &mut hashes,
            &mut map_entries,
            &mut next_block_index,
        )
        .await?;
    }

    let map_info = drive.content.info().await?;
    let block_offset = map_info.length;
    let byte_offset = u64::try_from(map_info.byte_length)
        .map_err(|_| Error::InvalidBlockMap("negative content byte length".into()))?;
    let map_blocks = encode_block_map(&map_entries)?;
    if !map_blocks.is_empty() {
        drive.content.append_batch(&map_blocks).await?;
    }
    let byte_length = map_blocks.iter().try_fold(0u64, |total, block| {
        total
            .checked_add(block.len() as u64)
            .ok_or_else(|| Error::ResourceLimit("block map byte length overflows u64".into()))
    })?;
    Ok(BlobId {
        block_offset,
        block_length: map_blocks.len() as u64,
        byte_offset,
        byte_length,
        block_map: Some(true),
    })
}

fn extend_rabin_chunk(pending: &mut Vec<u8>, bytes: &[u8]) {
    let next_len = pending.len() + bytes.len();
    if next_len > pending.capacity() {
        // Retain bytewise push's power-of-two growth even for large input slices.
        let capacity = RABIN_MIN_SIZE.max(next_len.next_power_of_two());
        pending.reserve(capacity - pending.len());
    }
    pending.extend_from_slice(bytes);
}

async fn mirror_append_dedup_chunk(
    drive: &Hyperdrive,
    chunk: &[u8],
    hashes: &mut HashMap<[u8; 32], u64>,
    map_entries: &mut Vec<(u64, u64)>,
    next_block_index: &mut u64,
) -> Result<()> {
    if chunk.is_empty() {
        return Ok(());
    }
    let byte_length = chunk.len() as u64;
    let hash = crypto::hash_parts(&[chunk]);
    if let Some(&index) = hashes.get(&hash) {
        map_entries.push((index, byte_length));
        return Ok(());
    }
    let index = *next_block_index;
    drive.content.append(chunk).await?;
    *next_block_index = next_block_index
        .checked_add(1)
        .ok_or_else(|| Error::ResourceLimit("content block index overflows u64".into()))?;
    hashes.insert(hash, index);
    map_entries.push((index, byte_length));
    Ok(())
}

async fn blob_logical_byte_length(
    content: &SharedCore,
    blob: &BlobId,
    read_options: CoreReadOptions,
) -> Result<u64> {
    validate_blob_id(blob)?;
    if !blob.is_block_map() {
        return Ok(blob.byte_length);
    }
    let end = blob
        .block_offset
        .checked_add(blob.block_length)
        .ok_or_else(|| Error::InvalidBlockMap("block-map range overflows u64".into()))?;
    let mut total = 0u64;
    let mut entries = 0u64;
    for index in blob.block_offset..end {
        let buffer = content
            .get_with_options(index, read_options.clone())
            .await?
            .ok_or(Error::BlockNotAvailable)?;
        let mut cursor = 0usize;
        let count = decode_block_map_header(&buffer, &mut cursor)?;
        entries = entries.checked_add(count).ok_or_else(|| {
            Error::InvalidBlockMap("combined block map count overflows u64".into())
        })?;
        if entries > 0x10_0000 {
            return Err(Error::InvalidBlockMap(
                "combined block map is too large".into(),
            ));
        }
        for _ in 0..count {
            let _ = decode_compact_uint(&buffer, &mut cursor)?;
            let length = decode_compact_uint(&buffer, &mut cursor)?;
            total = total.checked_add(length).ok_or_else(|| {
                Error::InvalidBlockMap("mapped blob byteLength overflows u64".into())
            })?;
        }
    }
    Ok(total)
}

async fn get_blobs_length_for(db: &Hyperbee) -> Result<u64> {
    let mut length = 0;
    if db.version().await? <= 1 {
        return Ok(0);
    }
    // JS scans the root Hyperbee, not only the `files` sub-database. Values
    // without a `blob` property are ignored.
    let mut stream = db.traverse(TraverseConfig::default()).await?;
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
        let end = blob
            .block_offset
            .checked_add(blob.block_length)
            .ok_or_else(|| Error::InvalidBlockMap("blob block range overflows u64".into()))?;
        length = length.max(end);
    }
    Ok(length)
}

fn entries_traverse_config(options: &EntriesOptions) -> TraverseConfig {
    let (min_value, min_inclusive) = if let Some(gt) = options.gt.as_ref() {
        (LimitValue::Finite(gt.as_bytes().to_vec()), false)
    } else if let Some(gte) = options.gte.as_ref() {
        (LimitValue::Finite(gte.as_bytes().to_vec()), true)
    } else {
        (LimitValue::Infinite(InfiniteKeys::Negative), true)
    };
    let (max_value, max_inclusive) = if let Some(lt) = options.lt.as_ref() {
        (LimitValue::Finite(lt.as_bytes().to_vec()), false)
    } else if let Some(lte) = options.lte.as_ref() {
        (LimitValue::Finite(lte.as_bytes().to_vec()), true)
    } else {
        (LimitValue::Infinite(InfiniteKeys::Positive), true)
    };
    TraverseConfig {
        min_value,
        min_inclusive,
        max_value,
        max_inclusive,
        reversed: options.reverse,
        limit: options.limit,
    }
}

fn root_file_key(path: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(FILES_PREFIX.len() + 1 + path.len());
    key.extend_from_slice(FILES_PREFIX);
    key.push(0);
    key.extend_from_slice(path.as_bytes());
    key
}

fn root_file_namespace() -> Vec<u8> {
    let mut prefix = Vec::with_capacity(FILES_PREFIX.len() + 1);
    prefix.extend_from_slice(FILES_PREFIX);
    prefix.push(0);
    prefix
}

fn root_entries_traverse_config(options: &EntriesOptions) -> TraverseConfig {
    let namespace = root_file_namespace();
    let (min_value, min_inclusive) = if let Some(gt) = options.gt.as_ref() {
        (LimitValue::Finite(root_file_key(gt)), false)
    } else if let Some(gte) = options.gte.as_ref() {
        (LimitValue::Finite(root_file_key(gte)), true)
    } else {
        (LimitValue::Finite(namespace.clone()), false)
    };
    let (max_value, max_inclusive) = if let Some(lt) = options.lt.as_ref() {
        (LimitValue::Finite(root_file_key(lt)), false)
    } else if let Some(lte) = options.lte.as_ref() {
        (LimitValue::Finite(root_file_key(lte)), true)
    } else {
        (
            lexicographic_prefix_end(&namespace)
                .map(LimitValue::Finite)
                .unwrap_or(LimitValue::Infinite(InfiniteKeys::Positive)),
            false,
        )
    };
    TraverseConfig {
        min_value,
        min_inclusive,
        max_value,
        max_inclusive,
        reversed: options.reverse,
        limit: options.limit,
    }
}

fn files_root_range(folder: &str) -> TraverseConfig {
    let prefix = root_file_key(&format!("{folder}/"));
    let max_value = lexicographic_prefix_end(&prefix)
        .map(LimitValue::Finite)
        .unwrap_or(LimitValue::Infinite(InfiniteKeys::Positive));
    TraverseConfig {
        min_value: LimitValue::Finite(prefix),
        min_inclusive: true,
        max_value,
        max_inclusive: false,
        reversed: false,
        limit: None,
    }
}

fn decode_root_file_entry_optional(item: hyperbee::KeyValueData) -> Result<Option<Entry>> {
    let Some(value) = item.value else {
        return Ok(None);
    };
    let namespace = root_file_namespace();
    let key = item.key.strip_prefix(namespace.as_slice()).ok_or_else(|| {
        Error::InvalidPath("Hyperbee entry is outside the Hyperdrive files namespace".into())
    })?;
    let key =
        String::from_utf8(key.to_vec()).map_err(|error| Error::InvalidPath(error.to_string()))?;
    Ok(Some(Entry {
        seq: item.seq,
        key,
        value: serde_json::from_slice(&value)?,
    }))
}

async fn entry_normalized_from(
    files: &hyperbee::prefixed::Prefixed,
    name: &str,
) -> Result<Option<Entry>> {
    let Some((seq, Some(value))) = files.get(name.as_bytes()).await? else {
        return Ok(None);
    };
    Ok(Some(Entry {
        seq,
        key: name.to_string(),
        value: serde_json::from_slice(&value)?,
    }))
}

fn decode_root_file_entry(item: hyperbee::KeyValueData) -> Result<Entry> {
    decode_root_file_entry_optional(item)?.ok_or_else(|| {
        Error::InvalidPath("Hyperdrive diff contained a deleted raw tree entry".into())
    })
}

async fn has_blob(content: &SharedCore, id: &BlobId) -> Result<bool> {
    validate_blob_id(id)?;
    if !id.is_block_map() {
        let end = id
            .block_offset
            .checked_add(id.block_length)
            .ok_or_else(|| Error::InvalidBlockMap("blob block range overflows u64".into()))?;
        return Ok(content.has_range(id.block_offset, end).await?);
    }

    if id.block_length > MAX_MAP_BLOCKS {
        return Err(Error::InvalidBlockMap("block map is too large".into()));
    }
    let map_end = id
        .block_offset
        .checked_add(id.block_length)
        .ok_or_else(|| Error::InvalidBlockMap("block-map range overflows u64".into()))?;
    let mut total = 0u64;
    for index in id.block_offset..map_end {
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
            let _byte_length = decode_compact_uint(&buffer, &mut cursor)?;
            if !content.has(mapped_index).await? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

async fn clear_blob(content: &SharedCore, blob: &BlobId) -> Result<()> {
    validate_blob_id(blob)?;
    if blob.is_block_map() && validate_block_map_available(content, blob).await? {
        clear_block_map_entries(content, blob).await?;
    }
    let end = blob
        .block_offset
        .checked_add(blob.block_length)
        .ok_or_else(|| Error::InvalidBlockMap("blob block range overflows u64".into()))?;
    content.clear(blob.block_offset, end).await?;
    Ok(())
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
    if id.block_length > MAX_MAP_BLOCKS {
        return Err(Error::InvalidBlockMap("block map is too large".into()));
    }

    let end = id
        .block_offset
        .checked_add(id.block_length)
        .ok_or_else(|| Error::InvalidBlockMap("block-map range overflows u64".into()))?;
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
            mapped_index
                .checked_add(1)
                .ok_or_else(|| Error::InvalidBlockMap("mapped block index overflows u64".into()))?;
            let _byte_length = decode_compact_uint(&buffer, &mut cursor)?;
        }
    }
    Ok(true)
}

async fn clear_block_map_entries(content: &SharedCore, id: &BlobId) -> Result<()> {
    let map_end = id
        .block_offset
        .checked_add(id.block_length)
        .ok_or_else(|| Error::InvalidBlockMap("block-map range overflows u64".into()))?;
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
            let mapped_end = mapped_index
                .checked_add(1)
                .ok_or_else(|| Error::InvalidBlockMap("mapped block index overflows u64".into()))?;

            // Map blocks are cleared by the caller after the complete map has
            // been consumed. Clearing one here can otherwise make a later map
            // block disappear before this streaming pass reaches it.
            if mapped_index >= id.block_offset && mapped_index < map_end {
                continue;
            }

            match pending_range {
                Some((start, end)) if mapped_index <= end && mapped_end >= start => {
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

    if (id.byte_length == 0) != (id.block_length == 0) {
        return Err(Error::InvalidBlockMap(format!(
            "ordinary blob blockLength {} is inconsistent with byteLength {}",
            id.block_length, id.byte_length
        )));
    }
    Ok(())
}

fn core_read_options(options: ReadOptions) -> CoreReadOptions {
    CoreReadOptions {
        wait: Some(options.wait),
        timeout_ms: Some(options.timeout_ms),
        ..CoreReadOptions::default()
    }
}

fn nowait() -> CoreReadOptions {
    CoreReadOptions {
        wait: Some(false),
        ..CoreReadOptions::default()
    }
}

fn encode_block_map(entries: &[(u64, u64)]) -> Result<Vec<Vec<u8>>> {
    let chunks = entries.chunks(ENTRIES_PER_MAP_BLOCK);
    if chunks.len() > MAX_MAP_BLOCKS as usize {
        return Err(Error::InvalidBlockMap("block map is too large".into()));
    }
    let mut maps = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let mut buffer = Vec::with_capacity(chunk.len().saturating_mul(6).saturating_add(8));
        encode_compact_uint(&mut buffer, 0);
        encode_compact_uint(&mut buffer, chunk.len() as u64);
        for &(index, byte_length) in chunk {
            encode_compact_uint(&mut buffer, index);
            encode_compact_uint(&mut buffer, byte_length);
        }
        maps.push(buffer);
    }
    Ok(maps)
}

fn encode_compact_uint(buffer: &mut Vec<u8>, value: u64) {
    if value <= 0xfc {
        buffer.push(value as u8);
    } else if value <= 0xffff {
        buffer.push(0xfd);
        buffer.extend_from_slice(&(value as u16).to_le_bytes());
    } else if value <= 0xffff_ffff {
        buffer.push(0xfe);
        buffer.extend_from_slice(&(value as u32).to_le_bytes());
    } else {
        buffer.push(0xff);
        buffer.extend_from_slice(&value.to_le_bytes());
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

    mod mirror_key_collection {
        use super::*;

        fn strings(values: &[&str]) -> Vec<String> {
            values.iter().map(|value| (*value).into()).collect()
        }

        #[tokio::test]
        async fn projected_keys_preserve_complete_order_duplicates_and_selection() {
            let drive = Hyperdrive::memory().await.unwrap();
            for name in [
                "/docs",
                "/docs/a",
                "/docs/sub",
                "/docs/sub/b",
                "/other/c",
                "/gone",
            ] {
                drive
                    .put(
                        name,
                        name.as_bytes(),
                        PutOptions {
                            metadata: Some(json!({"label": name, "note": "Café 資料"})),
                            ..PutOptions::default()
                        },
                    )
                    .await
                    .unwrap();
            }
            drive.delete("/gone").await.unwrap();
            let cases = [
                (
                    strings(&["/"]),
                    vec![],
                    None,
                    strings(&["/docs", "/docs/a", "/docs/sub", "/docs/sub/b", "/other/c"]),
                ),
                (
                    strings(&["/docs", "/docs/sub", "/missing"]),
                    vec![],
                    None,
                    strings(&[
                        "/docs/a",
                        "/docs/sub",
                        "/docs/sub/b",
                        "/docs",
                        "/docs/sub/b",
                        "/docs/sub",
                    ]),
                ),
                (
                    strings(&["/docs", "/docs/sub"]),
                    strings(&["/docs/sub"]),
                    None,
                    strings(&["/docs/a", "/docs", "/docs/sub"]),
                ),
                (
                    strings(&["/docs", "/docs/sub"]),
                    strings(&["/docs"]),
                    None,
                    strings(&["/docs", "/docs/sub"]),
                ),
                (
                    strings(&["/"]),
                    strings(&["/"]),
                    Some(strings(&["/docs/sub/b", "/missing", "/docs/sub/b"])),
                    strings(&["/docs/sub/b", "/missing", "/docs/sub/b"]),
                ),
                (strings(&["/missing"]), vec![], None, vec![]),
            ];
            let version = drive.version().await.unwrap();
            for (prefixes, ignored, explicit, expected) in cases {
                assert_eq!(
                    legacy_keys(&drive, &prefixes, explicit.as_deref(), &ignored)
                        .await
                        .unwrap(),
                    expected
                );
                assert_eq!(
                    mirror_candidate_keys(&drive, &prefixes, explicit.as_deref(), &ignored)
                        .await
                        .unwrap(),
                    expected
                );
            }
            let empty = Hyperdrive::memory().await.unwrap();
            assert!(
                mirror_candidate_keys(&empty, &strings(&["/"]), None, &[])
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(drive.version().await.unwrap(), version);
        }

        #[tokio::test]
        async fn projection_keeps_metadata_decoding_bounds_and_error_precedence() {
            let drive = Hyperdrive::memory().await.unwrap();
            let first = drive
                .put(
                    "/docs/a",
                    b"a",
                    PutOptions {
                        executable: true,
                        metadata: Some(json!({"name": "a", "note": "Café"})),
                    },
                )
                .await
                .unwrap();
            // Ordinary damaged metadata: the exact-prefix entry is read after
            // the walk, and an ignored descendant must still be decoded.
            drive.files().put(b"/docs", Some(b"[]")).await.unwrap();
            drive.files().put(b"/docs/b", Some(b"{")).await.unwrap();
            drive
                .files()
                .put(b"/elsewhere/a", Some(b"{"))
                .await
                .unwrap();
            let expected = format!(
                "JSON error: {}",
                serde_json::from_slice::<FileValue>(b"{").unwrap_err()
            );
            let prefixes = strings(&["/docs"]);
            let ignored = strings(&["/docs/b"]);
            for error in [
                legacy_keys(&drive, &prefixes, None, &ignored)
                    .await
                    .unwrap_err(),
                mirror_candidate_keys(&drive, &prefixes, None, &ignored)
                    .await
                    .unwrap_err(),
            ] {
                assert!(matches!(&error, Error::Json(_)));
                assert_eq!(error.to_string(), expected);
            }
            // Bounds exclude the damaged sibling; public Entry collection must
            // preserve seq, key and every FileValue field, not just the key.
            assert_eq!(
                drive
                    .entries_under_matching("/docs", Some("/docs/a"), None)
                    .await
                    .unwrap(),
                vec![first]
            );
            assert_eq!(
                drive
                    .projected_entries_under_matching("/docs", Some("/docs/a"), None, |entry| entry
                        .key)
                    .await
                    .unwrap(),
                strings(&["/docs/a"])
            );
            for error in [
                drive
                    .entries_under_matching("/docs", None, Some(1))
                    .await
                    .unwrap_err(),
                drive
                    .projected_entries_under_matching("/docs", None, Some(1), |entry| entry.key)
                    .await
                    .unwrap_err(),
            ] {
                assert!(matches!(&error, Error::ResourceLimit(_)));
                assert_eq!(
                    error.to_string(),
                    "resource limit exceeded: file list exceeds 1 entries"
                );
            }
        }

        #[tokio::test]
        async fn projected_mirror_keeps_dry_run_content_metadata_and_prune() {
            let src = Hyperdrive::memory().await.unwrap();
            let dst = Hyperdrive::memory().await.unwrap();
            for (name, bytes) in [
                ("/docs/same", "same"),
                ("/docs/change", "new"),
                ("/docs/new", "added"),
                ("/docs/ignored", "ignored-new"),
            ] {
                src.put(name, bytes.as_bytes(), PutOptions::default())
                    .await
                    .unwrap();
            }
            for (name, bytes) in [
                ("/docs/same", "same"),
                ("/docs/change", "old"),
                ("/docs/remove", "removed"),
                ("/docs/ignored", "ignored-old"),
                ("/outside", "outside"),
            ] {
                dst.put(name, bytes.as_bytes(), PutOptions::default())
                    .await
                    .unwrap();
            }
            src.put(
                "/docs/meta",
                b"payload",
                PutOptions {
                    executable: true,
                    metadata: Some(json!({"revision": 2})),
                },
            )
            .await
            .unwrap();
            let old_meta = dst
                .put(
                    "/docs/meta",
                    b"payload",
                    PutOptions {
                        metadata: Some(json!({"revision": 1})),
                        ..PutOptions::default()
                    },
                )
                .await
                .unwrap();
            let before = dst.entries(EntriesOptions::default()).await.unwrap();
            let before_version = dst.version().await.unwrap();
            let source_before = src.entries(EntriesOptions::default()).await.unwrap();
            for dry_run in [true, false] {
                let report = src
                    .mirror(
                        &dst,
                        MirrorOptions {
                            prefixes: strings(&["/docs"]),
                            ignore: strings(&["/docs/ignored"]),
                            batch: true,
                            preload: false,
                            dry_run,
                            ..MirrorOptions::default()
                        },
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    report.count,
                    MirrorCounts {
                        files: 4,
                        add: 1,
                        remove: 1,
                        change: 2
                    }
                );
                if dry_run {
                    assert_eq!(
                        dst.entries(EntriesOptions::default()).await.unwrap(),
                        before
                    );
                    assert_eq!(dst.version().await.unwrap(), before_version);
                }
            }
            for (name, expected) in [
                ("/docs/same", "same"),
                ("/docs/change", "new"),
                ("/docs/new", "added"),
                ("/docs/meta", "payload"),
                ("/docs/ignored", "ignored-old"),
                ("/outside", "outside"),
            ] {
                assert_eq!(dst.get(name).await.unwrap().unwrap(), expected.as_bytes());
            }
            assert!(dst.entry("/docs/remove", false).await.unwrap().is_none());
            let meta = dst.entry("/docs/meta", false).await.unwrap().unwrap();
            assert!(meta.value.executable);
            assert_eq!(meta.value.metadata, Some(json!({"revision": 2})));
            assert_eq!(meta.value.blob, old_meta.value.blob);
            assert_eq!(
                src.entries(EntriesOptions::default()).await.unwrap(),
                source_before
            );
        }

        #[cfg(all(target_os = "linux", not(debug_assertions)))]
        #[tokio::test]
        #[ignore = "R88_PHASE=prepare once, then legacy|candidate in fresh processes on the same local fixture"]
        async fn mirror_key_collection_workload() {
            fn name(index: usize) -> String {
                format!("/files/group-{:06}/item-{index:012}.txt", index / 256)
            }
            fn value(index: usize, rich: bool) -> FileValue {
                // Empty files keep this an index/metadata workload; ordinary
                // content copying is covered by the integration test above.
                let metadata = rich.then(
                    || json!({"index": index, "note": format!("{index:012}:{}", "m".repeat(1024))}),
                );
                FileValue::file(
                    BlobId {
                        block_offset: 0,
                        block_length: 0,
                        byte_offset: 0,
                        byte_length: 0,
                        block_map: None,
                    },
                    index.is_multiple_of(2),
                    metadata,
                )
            }
            fn cpu_ticks() -> u64 {
                let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
                let fields: Vec<_> = stat
                    .rsplit_once(") ")
                    .unwrap()
                    .1
                    .split_whitespace()
                    .collect();
                fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
            }
            fn kib(status: &str, field: &str) -> u64 {
                status
                    .lines()
                    .find(|line| line.starts_with(field))
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .parse()
                    .unwrap()
            }

            let phase = std::env::var("R88_PHASE").expect("prepare|measure");
            let directory = std::path::PathBuf::from(
                std::env::var_os("R88_FIXTURE").expect("owned local fixture path"),
            );
            let count: usize = std::env::var("R88_ENTRIES")
                .expect("entry count")
                .parse()
                .unwrap();
            assert!(count > 0);
            let metadata = std::env::var("R88_METADATA").expect("compact|rich");
            let rich = match metadata.as_str() {
                "compact" => false,
                "rich" => true,
                _ => panic!("R88_METADATA must be compact or rich"),
            };
            if phase == "prepare" {
                // Refuse to replace an existing fixture. Prepare each size/regime
                // once, outside all measured processes, with bounded write batches.
                std::fs::create_dir(&directory).unwrap();
                let drive = Hyperdrive::create(&directory).await.unwrap();
                for first in (0..count).step_by(1024) {
                    let batch = drive.batch().await.unwrap();
                    for index in first..(first + 1024).min(count) {
                        batch
                            .put_entry(&name(index), value(index, rich))
                            .await
                            .unwrap();
                    }
                    batch.flush().await.unwrap();
                }
                drive.close().await.unwrap();
                println!("phase=prepare metadata={metadata} entries={count}");
                return;
            }
            assert_eq!(phase, "measure");
            assert!(directory.join("db").is_dir());
            assert!(directory.join("content").is_dir());
            let selection = std::env::var("R88_COLLECTOR").expect("legacy|candidate");
            let legacy = match selection.as_str() {
                "legacy" => true,
                "candidate" => false,
                _ => panic!("R88_COLLECTOR must be legacy or candidate"),
            };
            let drive = Hyperdrive::create(&directory).await.unwrap();
            let version = drive.version().await.unwrap();
            let prefixes = strings(&["/"]);
            let setup_hwm = kib(
                &std::fs::read_to_string("/proc/self/status").unwrap(),
                "VmHWM:",
            );
            let before_cpu = cpu_ticks();
            let started = std::time::Instant::now();
            let keys = if legacy {
                legacy_keys(&drive, &prefixes, None, &[]).await.unwrap()
            } else {
                mirror_candidate_keys(&drive, &prefixes, None, &[])
                    .await
                    .unwrap()
            };
            let elapsed = started.elapsed();
            let cpu = cpu_ticks() - before_cpu;
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let hwm = kib(&status, "VmHWM:");
            let rss = kib(&status, "VmRSS:");

            // Complete ordered output and input metadata oracles follow metrics.
            // No fixture clone, full metadata list or validation pass warms setup.
            assert_eq!(keys.len(), count);
            for (index, key) in keys.iter().enumerate() {
                assert_eq!(key, &name(index));
            }
            assert_eq!(
                keys,
                legacy_keys(&drive, &prefixes, None, &[]).await.unwrap()
            );
            let mut entries = drive
                .entries_stream(EntriesOptions::default())
                .await
                .unwrap();
            let mut seen = 0;
            while let Some(entry) = entries.next().await {
                let entry = entry.unwrap();
                assert_eq!(entry.key, name(seen));
                assert_eq!(entry.value, value(seen, rich));
                seen += 1;
            }
            assert_eq!(seen, count);
            assert_eq!(drive.version().await.unwrap(), version);
            let key_bytes: usize = keys.iter().map(String::len).sum();
            drive.close().await.unwrap();
            println!(
                "collector={selection} metadata={metadata} entries={count} keys={} key_bytes={key_bytes} collect_us={} cpu_ticks={cpu} setup_hwm_kib={setup_hwm} hwm_kib={hwm} rss_kib={rss} version={version}",
                keys.len(),
                elapsed.as_micros(),
            );
        }

        // Frozen 0bbc26ce helper; only its function name is changed.
        async fn legacy_keys(
            drive: &Hyperdrive,
            prefixes: &[String],
            explicit: Option<&[String]>,
            ignored: &[String],
        ) -> Result<Vec<String>> {
            if let Some(explicit) = explicit {
                // `mirror-drive`'s explicit `entries` option bypasses list-level ignore.
                return Ok(explicit.to_vec());
            }
            let mut keys = Vec::new();
            for prefix in prefixes {
                let folder = if prefix == "/" { "" } else { prefix.as_str() };
                for entry in drive.list(folder, ListOptions::default()).await? {
                    if !mirror_ignored(&entry.key, ignored) {
                        keys.push(entry.key);
                    }
                }
                // `mirror-drive` checks an exact non-root prefix after the ignored list
                // traversal, so the prefix entry itself is not filtered by `ignore`.
                if prefix != "/" && drive.entry(prefix, false).await?.is_some() {
                    keys.push(prefix.clone());
                }
            }
            Ok(keys)
        }
    }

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

    mod limited_fold {
        use super::*;
        use hypercore::replication::{SessionHook, ValueEncoding};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };

        async fn read_blob(
            drive: &Hyperdrive,
            id: &BlobId,
            limit: usize,
            reader: usize,
        ) -> Result<Vec<u8>> {
            match reader {
                0 => frozen_get_blob_limited(drive, id, limit, nowait()).await,
                1 => drive.get_blob_limited(id, limit, nowait()).await,
                2 => {
                    drive
                        .fold_blob_limited(
                            id,
                            limit,
                            nowait(),
                            |_| Vec::new(),
                            |bytes, chunk| bytes.extend_from_slice(chunk),
                        )
                        .await
                }
                _ => unreachable!(),
            }
        }

        async fn compare_blob(
            drive: &Hyperdrive,
            id: &BlobId,
            limit: usize,
            expected_reads: &[u64],
        ) -> std::result::Result<Vec<u8>, String> {
            let reads = Arc::new(Mutex::new(Vec::new()));
            let observed = reads.clone();
            drive.content.set_onseq(Some(SessionHook::new(move |index| {
                observed.lock().unwrap().push(index);
            })));
            let baseline = read_blob(drive, id, limit, 0)
                .await
                .map_err(|error| format!("{error:?}"));
            assert_eq!(*reads.lock().unwrap(), expected_reads);
            for reader in 1..=2 {
                reads.lock().unwrap().clear();
                let actual = read_blob(drive, id, limit, reader)
                    .await
                    .map_err(|error| format!("{error:?}"));
                assert_eq!(actual, baseline);
                assert_eq!(*reads.lock().unwrap(), expected_reads);
            }
            drive.content.set_onseq(None);
            baseline
        }

        #[tokio::test]
        async fn ordinary_reads_keep_limits_truncation_missing_blocks_and_error_order() {
            let drive = Hyperdrive::memory().await.unwrap();
            drive.content.append(b"abc").await.unwrap();
            drive.content.append(b"defgh").await.unwrap();
            let mut id = BlobId {
                block_offset: 0,
                block_length: 2,
                byte_offset: 999, // Whole-file get uses the block range.
                byte_length: 6,
                block_map: None,
            };
            assert_eq!(
                compare_blob(&drive, &id, 6, &[0, 1]).await.unwrap(),
                b"abcdef"
            );
            id.byte_length = 2;
            assert_eq!(compare_blob(&drive, &id, 2, &[0]).await.unwrap(), b"ab");
            id.byte_length = 9;
            assert_eq!(
                compare_blob(&drive, &id, 9, &[0, 1]).await.unwrap_err(),
                "InvalidBlockMap(\"blob contains 8 bytes but metadata declares 9\")"
            );
            drive.content.clear(0, 1).await.unwrap();
            assert_eq!(
                compare_blob(&drive, &id, 8, &[]).await.unwrap_err(),
                "ResourceLimit(\"blob byteLength 9 exceeds 8 bytes\")"
            );
            assert_eq!(
                compare_blob(&drive, &id, 9, &[0]).await.unwrap_err(),
                "BlockNotAvailable"
            );
            id.byte_length = 0;
            assert!(
                compare_blob(&drive, &id, 0, &[])
                    .await
                    .unwrap_err()
                    .starts_with("InvalidBlockMap")
            );
            id.block_length = 0;
            assert!(compare_blob(&drive, &id, 0, &[]).await.unwrap().is_empty());
            id.block_offset = u64::MAX;
            id.block_length = 2;
            id.byte_length = 1;
            assert_eq!(
                compare_blob(&drive, &id, 0, &[]).await.unwrap_err(),
                "ResourceLimit(\"blob byteLength 1 exceeds 0 bytes\")"
            );
            assert_eq!(
                compare_blob(&drive, &id, 1, &[]).await.unwrap_err(),
                "InvalidBlockMap(\"blob block range overflows u64\")"
            );
        }

        #[tokio::test]
        async fn mapped_reads_keep_two_pass_order_references_and_preflight_errors() {
            let drive = Hyperdrive::memory().await.unwrap();
            for block in [
                b"abc".as_slice(),
                b"defgh",
                &[0, 3, 1, 2, 0, 3, 1, 0],
                &[0, 2, 0, 1, 1, 3],
                &[1],
                &[0, 1, 1, 6],
            ] {
                drive.content.append(block).await.unwrap();
            }
            let mut id = BlobId {
                block_offset: 2,
                block_length: 2,
                byte_offset: 999,
                byte_length: 14,
                block_map: Some(true),
            };
            assert_eq!(
                compare_blob(&drive, &id, 9, &[2, 3, 2, 1, 0, 1, 3, 0, 1])
                    .await
                    .unwrap(),
                b"deabcadef"
            );
            let slices = drive
                .fold_blob_limited(
                    &id,
                    9,
                    nowait(),
                    |_| Vec::new(),
                    |slices, chunk| slices.push(chunk.to_vec()),
                )
                .await
                .unwrap();
            assert_eq!(
                slices,
                [
                    b"de".to_vec(),
                    b"abc".to_vec(),
                    Vec::new(),
                    b"a".to_vec(),
                    b"def".to_vec(),
                ]
            );
            assert_eq!(
                compare_blob(&drive, &id, 8, &[2, 3]).await.unwrap_err(),
                "ResourceLimit(\"mapped blob length exceeds 8 bytes\")"
            );
            // The malformed second map wins before an unavailable mapped block.
            drive.content.clear(0, 1).await.unwrap();
            id.block_offset = 3;
            assert!(
                compare_blob(&drive, &id, 9, &[3, 4])
                    .await
                    .unwrap_err()
                    .starts_with("InvalidBlockMap")
            );
            id.block_offset = 2;
            assert_eq!(
                compare_blob(&drive, &id, 9, &[2, 3, 2, 1, 0])
                    .await
                    .unwrap_err(),
                "BlockNotAvailable"
            );
            id.block_offset = 5;
            id.block_length = 1;
            assert_eq!(
                compare_blob(&drive, &id, 6, &[5, 5, 1]).await.unwrap_err(),
                "InvalidBlockMap(\"mapped block is shorter than its byteLength\")"
            );
            id.block_length = 65;
            assert_eq!(
                compare_blob(&drive, &id, 0, &[]).await.unwrap_err(),
                "InvalidBlockMap(\"block map is too large\")"
            );
            id.block_offset = u64::MAX;
            id.block_length = 2;
            assert_eq!(
                compare_blob(&drive, &id, 0, &[]).await.unwrap_err(),
                "InvalidBlockMap(\"block-map range overflows u64\")"
            );
        }

        #[derive(Debug)]
        struct SecondMapRead {
            reads: AtomicUsize,
            fail: bool,
        }

        impl ValueEncoding for SecondMapRead {
            fn encode(
                &self,
                value: &[u8],
            ) -> std::result::Result<Vec<u8>, hypercore::HypercoreError> {
                Ok(value.to_vec())
            }
            fn decode(
                &self,
                value: &[u8],
            ) -> std::result::Result<Vec<u8>, hypercore::HypercoreError> {
                if value == [0, 1, 1, 1] && self.reads.fetch_add(1, Ordering::SeqCst) == 1 {
                    if self.fail {
                        return Err(hypercore::HypercoreError::InvalidOperation {
                            context: "second map read failed".into(),
                        });
                    }
                    // Model a live second read with a larger logical length.
                    return Ok(vec![0, 1, 1, 3]);
                }
                Ok(value.to_vec())
            }
        }

        #[tokio::test]
        async fn second_map_read_remains_live_and_can_fail_after_prior_output() {
            let drive = Hyperdrive::memory().await.unwrap();
            for block in [b"A".as_slice(), b"BBB", &[0, 1, 0, 1], &[0, 1, 1, 1]] {
                drive.content.append(block).await.unwrap();
            }
            let id = BlobId {
                block_offset: 2,
                block_length: 2,
                byte_offset: 4,
                byte_length: 8,
                block_map: Some(true),
            };
            for fail in [false, true] {
                let mut baseline = None;
                for reader in 0..=2 {
                    drive
                        .content
                        .set_value_encoding(Some(Arc::new(SecondMapRead {
                            reads: AtomicUsize::new(0),
                            fail,
                        })))
                        .unwrap();
                    let reads = Arc::new(Mutex::new(Vec::new()));
                    let observed = reads.clone();
                    drive.content.set_onseq(Some(SessionHook::new(move |index| {
                        observed.lock().unwrap().push(index);
                    })));
                    let mut callbacks = Vec::new();
                    let actual = if reader == 2 {
                        drive
                            .fold_blob_limited(
                                &id,
                                2,
                                nowait(),
                                |_| Vec::new(),
                                |bytes, chunk| {
                                    callbacks.push(chunk.to_vec());
                                    bytes.extend_from_slice(chunk);
                                },
                            )
                            .await
                    } else {
                        read_blob(&drive, &id, 2, reader).await
                    }
                    .map_err(|error| format!("{error:?}"));
                    if fail {
                        assert!(
                            actual
                                .as_ref()
                                .unwrap_err()
                                .contains("second map read failed")
                        );
                        assert_eq!(*reads.lock().unwrap(), [2, 3, 2, 0, 3]);
                        if reader == 2 {
                            assert_eq!(callbacks, [b"A".to_vec()]);
                        }
                    } else {
                        assert_eq!(actual.as_ref().unwrap(), b"ABBB");
                        assert_eq!(*reads.lock().unwrap(), [2, 3, 2, 0, 3, 1]);
                        if reader == 2 {
                            assert_eq!(callbacks, [b"A".to_vec(), b"BBB".to_vec()]);
                        }
                    }
                    if let Some(expected) = &baseline {
                        assert_eq!(&actual, expected);
                    } else {
                        baseline = Some(actual);
                    }
                }
            }
            drive.content.set_onseq(None);
            drive.content.set_value_encoding(None).unwrap();
        }

        #[tokio::test]
        async fn public_fold_keeps_empty_missing_link_and_default_wait_behavior() {
            let drive = Hyperdrive::memory().await.unwrap();
            drive
                .put("/empty", b"", PutOptions::default())
                .await
                .unwrap();
            drive.symlink("/link", "/empty", None).await.unwrap();
            assert_eq!(
                drive
                    .fold_limited("/empty", 0, 17, |_, _| panic!("zero-block file"))
                    .await
                    .unwrap(),
                Some(17)
            );
            for name in ["/empty", "/missing", "/link", "/"] {
                let expected = drive
                    .get_limited(name, 0)
                    .await
                    .map_err(|error| format!("{error:?}"));
                let actual = drive
                    .fold_limited(name, 0, Vec::new(), |bytes, chunk| {
                        bytes.extend_from_slice(chunk)
                    })
                    .await
                    .map_err(|error| format!("{error:?}"));
                assert_eq!(actual, expected);
            }
            let payload = vec![b'x'; BLOB_BLOCK_SIZE + 1];
            drive
                .put("/file", &payload, PutOptions::default())
                .await
                .unwrap();
            assert_eq!(
                drive
                    .fold_limited("/file", payload.len(), Vec::new(), |bytes, chunk| bytes
                        .extend_from_slice(chunk))
                    .await
                    .unwrap(),
                Some(payload)
            );
            drive.clear("/file").await.unwrap();
            let (waited, observed) = tokio::sync::oneshot::channel();
            let waited = Mutex::new(Some(waited));
            drive.content.set_onwait(Some(SessionHook::new(move |_| {
                if let Some(waited) = waited.lock().unwrap().take() {
                    waited.send(()).unwrap();
                }
            })));
            let pending = drive.fold_limited("/file", BLOB_BLOCK_SIZE + 1, (), |_, _| {
                panic!("cleared content")
            });
            tokio::pin!(pending);
            tokio::select! {
                result = &mut pending => panic!("default read returned before content was available: {result:?}"),
                result = observed => result.unwrap(),
            }
            drive.content.set_onwait(None);
        }

        // Frozen read behavior from a73a0c47.
        async fn frozen_get_blob_limited(
            drive: &Hyperdrive,
            id: &BlobId,
            max_bytes: usize,
            read_options: CoreReadOptions,
        ) -> Result<Vec<u8>> {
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
                let map_end = id
                    .block_offset
                    .checked_add(id.block_length)
                    .ok_or_else(|| {
                        Error::InvalidBlockMap("block-map range overflows u64".into())
                    })?;
                let mut mapped_length = 0u64;
                let mut entry_count = 0u64;
                for map_index in id.block_offset..map_end {
                    let buffer = drive
                        .content
                        .get_with_options(map_index, read_options.clone())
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
                        mapped_length =
                            mapped_length.checked_add(byte_length).ok_or_else(|| {
                                Error::InvalidBlockMap(
                                    "mapped blob byteLength overflows u64".into(),
                                )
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
                    let buffer = drive
                        .content
                        .get_with_options(map_index, read_options.clone())
                        .await?
                        .ok_or(Error::BlockNotAvailable)?;
                    let mut cursor = 0usize;
                    let count = decode_block_map_header(&buffer, &mut cursor)?;
                    for _ in 0..count {
                        let mapped_index = decode_compact_uint(&buffer, &mut cursor)?;
                        let byte_length = decode_compact_uint(&buffer, &mut cursor)?;
                        let block = drive
                            .content
                            .get_with_options(mapped_index, read_options.clone())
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

            let expected = usize::try_from(id.byte_length)
                .map_err(|_| Error::InvalidBlockMap("blob byteLength overflows usize".into()))?;
            let eager_capacity = BLOB_BLOCK_SIZE.checked_mul(16).unwrap_or(BLOB_BLOCK_SIZE);
            let mut output = Vec::with_capacity(expected.min(eager_capacity));
            let end = id
                .block_offset
                .checked_add(id.block_length)
                .ok_or_else(|| Error::InvalidBlockMap("blob block range overflows u64".into()))?;
            for index in id.block_offset..end {
                if output.len() == expected {
                    break;
                }
                let block = drive
                    .content
                    .get_with_options(index, read_options.clone())
                    .await?
                    .ok_or(Error::BlockNotAvailable)?;
                let remaining = expected - output.len();
                output.extend_from_slice(&block[..remaining.min(block.len())]);
            }
            if output.len() != expected {
                return Err(Error::InvalidBlockMap(format!(
                    "blob contains {} bytes but metadata declares {expected}",
                    output.len()
                )));
            }
            Ok(output)
        }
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
        drive
            .put("/other-a", b"a", PutOptions::default())
            .await
            .unwrap();
        drive
            .put("/other-b", b"b", PutOptions::default())
            .await
            .unwrap();
        drive
            .put("/wanted/a", b"a", PutOptions::default())
            .await
            .unwrap();
        assert_eq!(
            drive
                .paths_prefix_limited("/", "/wanted/", 1)
                .await
                .unwrap(),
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
        drive
            .put("/aaaa", b"a", PutOptions::default())
            .await
            .unwrap();
        drive
            .put("/bbbb", b"b", PutOptions::default())
            .await
            .unwrap();
        assert!(matches!(
            drive.paths_recursive_limited_bytes("/", 2, 9).await,
            Err(Error::ResourceLimit(_))
        ));
        assert_eq!(
            drive
                .paths_recursive_limited_bytes("/", 2, 10)
                .await
                .unwrap(),
            ["/aaaa", "/bbbb"]
        );
    }

    #[tokio::test]
    async fn recursive_path_pages_preserve_limits_and_cursor_order() {
        let drive = Hyperdrive::memory().await.unwrap();
        for path in ["/a", "/b", "/c", "/d", "/e"] {
            drive
                .put(path, path.as_bytes(), PutOptions::default())
                .await
                .unwrap();
        }
        assert_eq!(
            drive
                .validate_paths_recursive_limits("/", 5, 10)
                .await
                .unwrap(),
            5
        );
        assert!(matches!(
            drive
                .validate_paths_recursive_limits("/", 4, usize::MAX)
                .await,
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
        assert!(
            drive
                .paths_recursive_page_limited_bytes("/dir", Some("/other"), 2, 16)
                .await
                .is_err()
        );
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
            drive
                .get_with_options(
                    "/dedup",
                    ReadOptions {
                        wait: false,
                        timeout_ms: 0,
                    },
                )
                .await,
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
        assert!(
            drive
                .content
                .get_with_options(0, nowait())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            drive
                .content
                .get_with_options(1, nowait())
                .await
                .unwrap()
                .is_none()
        );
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
            drive
                .get_with_options(
                    "/x",
                    ReadOptions {
                        wait: false,
                        timeout_ms: 0,
                    },
                )
                .await,
            Err(Error::BlockNotAvailable)
        ));
    }

    #[tokio::test]
    async fn range_reads_match_for_owned_ordinary_and_mapped_files() {
        let drive = Hyperdrive::memory().await.unwrap();
        for (name, block_map) in [("/ordinary-range", false), ("/mapped-range", true)] {
            // The public writer preserves these two small logical block boundaries.
            let mut writer = drive
                .create_write_stream_with_options(
                    name,
                    WriteOptions {
                        put: PutOptions::default(),
                        dedup: false,
                        block_map,
                    },
                )
                .await
                .unwrap();
            writer.write(b"abcde").await.unwrap();
            writer.write(b"FGHIJ").await.unwrap();
            let entry = writer.finish().await.unwrap();
            let blob = entry.value.blob.as_ref().unwrap();
            assert_eq!(blob.is_block_map(), block_map);
            assert_eq!(drive.get(name).await.unwrap(), Some(b"abcdeFGHIJ".to_vec()));
            let bytes = b"abcdeFGHIJ";
            for start in 0..=bytes.len() + 1 {
                for length in [0, 1, 4, 20] {
                    let expected = bytes
                        .get(start..)
                        .map(|tail| &tail[..tail.len().min(length)]);
                    let actual = drive
                        .get_blobs()
                        .read_at(blob, start as u64, length as u32)
                        .await
                        .unwrap();
                    assert_eq!(actual.as_deref(), expected, "{name} {start}+{length}");
                }
            }
        }

        let ranges: &[(u64, Option<u64>, &[u8])] = &[
            (4, Some(1), b""), // Non-adjacent reversal inside the first block.
            (3, Some(2), b""), // Adjacent reversal already represents an empty slice.
            (9, Some(6), b""), // Non-adjacent reversal inside the second block.
            (8, Some(7), b""),
            (8, Some(1), b""), // Reversal across logical block boundaries.
            (0, Some(0), b"a"),
            (2, Some(2), b"c"), // Inclusive equal endpoints still select one byte.
            (6, Some(6), b"G"),
            (4, Some(6), b"eFG"),
            (3, None, b"deFGHIJ"),
            (8, Some(u64::MAX), b"IJ"),
            (0, None, b"abcdeFGHIJ"),
            (10, Some(10), b""),
            (10, None, b""),
            (11, None, b""),
        ];
        for name in ["/ordinary-range", "/mapped-range"] {
            for &(start, end, wanted) in ranges {
                assert_eq!(
                    drive.get_range(name, start, end).await.unwrap(),
                    Some(wanted.to_vec()),
                    "{name}: start={start}, end={end:?}"
                );
                assert_eq!(
                    drive
                        .get_range_with_options(
                            name,
                            start,
                            end,
                            ReadOptions {
                                wait: false,
                                timeout_ms: 0,
                            },
                        )
                        .await
                        .unwrap(),
                    Some(wanted.to_vec()),
                    "explicit read options: {name}, start={start}, end={end:?}"
                );
            }
        }
        drive
            .symlink("/range-link", "/mapped-range", None)
            .await
            .unwrap();
        for name in ["/missing-range", "/range-link"] {
            // An empty requested interval must not manufacture a present file.
            assert_eq!(drive.get_range(name, 4, Some(1)).await.unwrap(), None);
        }
    }

    #[tokio::test]
    async fn mapped_empty_ranges_preserve_validation_and_first_error_order() {
        let drive = Hyperdrive::memory().await.unwrap();
        let good_map = encode_block_map(&[(0, 5)]).unwrap();
        let short_map = encode_block_map(&[(0, 6)]).unwrap();
        let missing_map = encode_block_map(&[(5, 5)]).unwrap();
        assert_eq!(
            (good_map.len(), short_map.len(), missing_map.len()),
            (1, 1, 1)
        );
        let blocks: [&[u8]; 6] = [
            b"abcde",
            &good_map[0],
            &[1], // Unsupported map version immediately after the valid map.
            &short_map[0],
            &missing_map[0],
            b"abcde",
        ];
        for block in blocks {
            drive.content.append(block).await.unwrap();
        }
        // Model an unavailable owned payload while keeping every map available.
        drive.content.clear(5, 6).await.unwrap();
        let map_id = |first: usize, count: usize| BlobId {
            block_offset: first as u64,
            block_length: count as u64,
            byte_offset: blocks[..first].iter().map(|block| block.len() as u64).sum(),
            byte_length: blocks[first..first + count]
                .iter()
                .map(|block| block.len() as u64)
                .sum(),
            block_map: Some(true),
        };
        let mut no_maps = map_id(1, 1);
        // A bounded read is complete inside the first map. The next map's
        // bad header matters only when the requested range reaches it.
        for (start, length, bytes) in [(0, 5, &b"abcde"[..]), (1, 1, &b"b"[..]), (5, 0, &b""[..])] {
            let actual = drive
                .read_blob_range(&map_id(1, 2), start, BlobRangeEnd::Length(length), nowait())
                .await
                .unwrap();
            assert_eq!(actual.as_deref(), Some(bytes));
        }
        no_maps.block_length = 0;
        let mut too_many_maps = map_id(1, 1);
        too_many_maps.block_offset = u64::MAX;
        too_many_maps.block_length = 65;
        let mut overflowing_maps = map_id(1, 1);
        overflowing_maps.block_offset = u64::MAX;
        overflowing_maps.block_length = 2;
        let cases = [
            (
                "blob validation before map reads",
                no_maps,
                "InvalidBlockMap(\"non-empty block-map blob has no map blocks\")",
            ),
            (
                "map-count check before map-range overflow",
                too_many_maps,
                "InvalidBlockMap(\"block map is too large\")",
            ),
            (
                "map-range overflow before map reads",
                overflowing_maps,
                "InvalidBlockMap(\"block-map range overflows u64\")",
            ),
            (
                "first map header before empty-interval handling",
                map_id(2, 1),
                "InvalidBlockMap(\"unsupported block map version 1\")",
            ),
            (
                "unavailable payload before slicing",
                map_id(4, 1),
                "BlockNotAvailable",
            ),
            (
                "declared payload length before slicing",
                map_id(3, 1),
                "InvalidBlockMap(\"mapped block is shorter than its byteLength\")",
            ),
            (
                // After an empty slice in the last entry of a map, the existing
                // loop still fetches and validates the following map's header.
                "following map validation after empty slice",
                map_id(1, 2),
                "InvalidBlockMap(\"unsupported block map version 1\")",
            ),
        ];
        for (label, id, wanted) in cases {
            for (start, end) in [(3, 2), (4, 1)] {
                let error = drive
                    .get_blob_range(&id, start, Some(end), nowait())
                    .await
                    .unwrap_err();
                assert_eq!(format!("{error:?}"), wanted, "{label}: {start}..={end}");
            }
        }
        // The missing first payload must continue to win over the bad later map.
        drive.content.clear(0, 1).await.unwrap();
        for (start, end) in [(3, 2), (4, 1)] {
            assert!(matches!(
                drive
                    .get_blob_range(&map_id(1, 2), start, Some(end), nowait())
                    .await,
                Err(Error::BlockNotAvailable)
            ));
        }
    }

    #[tokio::test]
    async fn bounded_reads_need_only_maps_and_blocks_contributing_bytes() {
        let drive = Hyperdrive::memory().await.unwrap();
        let first_map = encode_block_map(&[(0, 1), (1, 0), (2, 1)]).unwrap();
        let next_map = encode_block_map(&[(0, 1)]).unwrap();
        for block in [&b"A"[..], b"unused", b"B", &first_map[0], &next_map[0]] {
            drive.content.append(block).await.unwrap();
        }
        let blob = BlobId {
            block_offset: 3,
            block_length: 2,
            byte_offset: 8,
            byte_length: (first_map[0].len() + next_map[0].len()) as u64,
            block_map: Some(true),
        };
        drive.content.clear(1, 2).await.unwrap();
        drive.content.clear(4, 5).await.unwrap();
        let read = |offset, length| {
            drive.read_blob_range(&blob, offset, BlobRangeEnd::Length(length), nowait())
        };
        assert_eq!(read(0, 2).await.unwrap().as_deref(), Some(&b"AB"[..]));
        assert_eq!(read(2, 0).await.unwrap().as_deref(), Some(&b""[..]));
        assert!(matches!(read(0, 3).await, Err(Error::BlockNotAvailable)));
        drive.content.clear(2, 3).await.unwrap();
        assert!(matches!(read(0, 2).await, Err(Error::BlockNotAvailable)));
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
            drive
                .get_with_options(
                    "/persisted",
                    ReadOptions {
                        wait: false,
                        timeout_ms: 0,
                    },
                )
                .await,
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

    #[tokio::test]
    async fn read_and_write_streams_cross_hyperblobs_block_boundaries() {
        let drive = Hyperdrive::memory().await.unwrap();
        let mut writer = drive
            .create_write_stream(
                "/stream",
                PutOptions {
                    executable: true,
                    metadata: Some(json!({"streamed": true})),
                },
            )
            .await
            .unwrap();
        writer
            .write(&vec![b'a'; BLOB_BLOCK_SIZE - 1])
            .await
            .unwrap();
        writer.write(b"b").await.unwrap();
        let entry = writer.finish().await.unwrap();
        assert_eq!(entry.value.blob.as_ref().unwrap().block_length, 2);
        assert!(entry.value.executable);

        let stream = drive
            .create_read_stream(
                "/stream",
                ReadStreamOptions {
                    start: BLOB_BLOCK_SIZE as u64 - 2,
                    length: Some(5),
                    chunk_size: 2,
                    ..ReadStreamOptions::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        let chunks = stream.collect::<Vec<_>>().await;
        let mut bytes = Vec::new();
        for chunk in chunks {
            bytes.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(bytes, b"ab");
    }

    #[tokio::test]
    async fn dedup_writer_reuses_existing_blocks_and_emits_v0_block_map() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive
            .put("/dedup", b"old", PutOptions::default())
            .await
            .unwrap();
        let before = drive.content_core().length().await.unwrap();

        let mut writer = drive
            .create_write_stream_with_options(
                "/dedup",
                WriteOptions {
                    put: PutOptions::default(),
                    dedup: true,
                    block_map: false,
                },
            )
            .await
            .unwrap();
        writer.write(b"old").await.unwrap();
        writer.write(b"new").await.unwrap();
        let entry = writer.finish().await.unwrap();
        let blob = entry.value.blob.as_ref().unwrap();

        assert!(blob.is_block_map());
        assert_eq!(blob.block_length, 1);
        assert_eq!(drive.get("/dedup").await.unwrap().unwrap(), b"oldnew");
        // One new logical data block plus one map block. The first logical
        // block points back at the original file's content block.
        assert_eq!(drive.content_core().length().await.unwrap() - before, 2);
        let map = drive
            .content_core()
            .get(blob.block_offset)
            .await
            .unwrap()
            .unwrap();
        let mut cursor = 0;
        assert_eq!(decode_block_map_header(&map, &mut cursor).unwrap(), 2);
        assert_eq!(decode_compact_uint(&map, &mut cursor).unwrap(), 0);
        assert_eq!(decode_compact_uint(&map, &mut cursor).unwrap(), 3);
        assert_eq!(decode_compact_uint(&map, &mut cursor).unwrap(), 1);
        assert_eq!(decode_compact_uint(&map, &mut cursor).unwrap(), 3);
    }

    #[test]
    fn rabin_chunker_matches_holepunch_boundaries_across_stream_chunks() {
        let mut chunker = RabinChunker::new();
        let mut state = 0x1234_5678u32;
        let mut chunk_len = 0usize;
        let mut boundaries = Vec::new();

        for _ in 0..4 * 1024 * 1024 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let byte = state as u8;
            chunk_len += 1;
            if chunker.push_byte(byte) {
                boundaries.push(chunk_len);
                chunk_len = 0;
            }
        }

        assert_eq!(boundaries, vec![1_417_111, 1_565_065, 1_139_142]);
        assert_eq!(chunk_len, 72_986);
    }

    #[test]
    fn rabin_chunker_preserves_minimum_and_maximum_cut_boundaries() {
        let min = RABIN_MIN_SIZE;
        let max = RABIN_MAX_SIZE;
        let zeros = std::iter::repeat_n(0, 2 * min);
        // The 1 is the oldest byte at the first eligible cut and leaves one byte later.
        let delayed = (0..=min).map(|i| u8::from(i == min - RABIN_WINDOW_SIZE));
        let capped = std::iter::repeat_n(0xa5, max + 65);

        let mut chunker = RabinChunker::new();
        let mut expected = [min, min, min + 1, max].into_iter();
        let mut chunk_len = 0;
        for byte in zeros.chain(delayed).chain(capped) {
            chunk_len += 1;
            if chunker.push_byte(byte) {
                assert_eq!(Some(chunk_len), expected.next());
                chunk_len = 0;
            }
        }
        assert_eq!(expected.next(), None);
        assert_eq!(chunk_len, 65);
    }

    #[test]
    fn rabin_chunker_bulk_slices_preserve_boundaries_and_capacity() {
        let min = RABIN_MIN_SIZE;
        let max = RABIN_MAX_SIZE;
        let mut payload = vec![0; 3 * min + 1];
        payload[3 * min - RABIN_WINDOW_SIZE] = 1;
        payload.resize(payload.len() + max + 65, 0xa5);

        for piece_len in [
            min - RABIN_WINDOW_SIZE - 1,
            min + 1,
            4 * min + 17,
            payload.len(),
        ] {
            let mut chunker = RabinChunker::new();
            let mut pending = Vec::new();
            extend_rabin_chunk(&mut pending, &[]);
            assert_eq!(pending.capacity(), 0);
            let mut expected = [min, min, min + 1, max].into_iter();
            for piece in payload.chunks(piece_len) {
                assert_eq!(chunker.scan_until_boundary(&[]), (0, false));
                let mut remaining = piece;
                while !remaining.is_empty() {
                    let (consumed, boundary) = chunker.scan_until_boundary(remaining);
                    assert!(consumed > 0 && consumed <= remaining.len());
                    assert!(boundary || consumed == remaining.len());
                    let old_len = pending.len();
                    extend_rabin_chunk(&mut pending, &remaining[..consumed]);
                    assert_eq!(&pending[old_len..], &remaining[..consumed]);
                    assert!(pending.capacity().is_power_of_two());
                    assert!((min..=max).contains(&pending.capacity()));
                    if boundary {
                        assert_eq!(Some(pending.len()), expected.next());
                        pending.clear();
                    }
                    remaining = &remaining[consumed..];
                }
            }
            assert_eq!(expected.next(), None);
            assert_eq!(pending, [0xa5; 65]);
            assert_eq!(pending.capacity(), max);
        }
    }

    #[tokio::test]
    async fn mirror_dedup_bulk_transformer_slices_preserve_data_and_errors() {
        let src = Hyperdrive::memory().await.unwrap();
        src.put("/x", b"source", PutOptions::default())
            .await
            .unwrap();

        for fail in [false, true] {
            let dst = Hyperdrive::memory().await.unwrap();
            let transformer: MirrorTransformer = std::sync::Arc::new(move |_, _| {
                let mut pieces = vec![
                    Ok(Vec::new()),
                    Ok(vec![0; RABIN_MIN_SIZE - 1]),
                    Ok(Vec::new()),
                    // Finish two chunks in this slice, leaving an uncommitted tail.
                    Ok(vec![0; RABIN_MIN_SIZE + 66]),
                ];
                if fail {
                    pieces.push(Err(Error::Io(std::io::Error::other(
                        "transform input failed",
                    ))));
                }
                pieces.push(Ok(Vec::new()));
                Ok(stream::iter(pieces).boxed())
            });
            let result = src
                .mirror(
                    &dst,
                    MirrorOptions {
                        dedup: true,
                        transformers: vec![transformer],
                        ..MirrorOptions::default()
                    },
                )
                .await;
            if fail {
                assert!(matches!(
                    result,
                    Err(Error::Io(error)) if error.to_string() == "transform input failed"
                ));
                assert!(dst.entry("/x", false).await.unwrap().is_none());
                // The repeated full chunk was appended once. No tail or map was written.
                assert_eq!(dst.content_core().length().await.unwrap(), 1);
            } else {
                result.unwrap();
                assert_eq!(
                    dst.get("/x").await.unwrap().unwrap(),
                    vec![0; 2 * RABIN_MIN_SIZE + 65]
                );
                assert_eq!(dst.content_core().length().await.unwrap(), 3);
                assert_eq!(
                    dst.content_core().get(1).await.unwrap().unwrap(),
                    vec![0; 65]
                );
            }
            assert_eq!(
                dst.content_core().get(0).await.unwrap().unwrap(),
                vec![0; RABIN_MIN_SIZE]
            );
        }
    }

    #[tokio::test]
    async fn mirror_dedup_reuses_unchanged_rabin_chunks_and_reports_preload() {
        let source = Hyperdrive::memory().await.unwrap();
        let destination = Hyperdrive::memory().await.unwrap();
        let mut payload = vec![0u8; 4 * 1024 * 1024];
        let mut state = 0x1234_5678u32;
        for byte in &mut payload {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *byte = state as u8;
        }

        source
            .put("/large", &payload, PutOptions::default())
            .await
            .unwrap();
        let before = destination.content_core().length().await.unwrap();
        let (first, progress) = source
            .mirror_with_progress(
                &destination,
                MirrorOptions {
                    dedup: true,
                    preload: true,
                    progress: true,
                    ..MirrorOptions::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(first.count.add, 1);
        assert_eq!(
            destination.content_core().length().await.unwrap() - before,
            5
        );
        assert_eq!(destination.get("/large").await.unwrap().unwrap(), payload);
        assert!(
            destination
                .entry("/large", false)
                .await
                .unwrap()
                .unwrap()
                .value
                .blob
                .unwrap()
                .is_block_map()
        );
        assert!(progress.preloaded);
        assert!(progress.finished);
        assert_eq!(progress.download_progress, 1.0);

        payload[2_000_000] ^= 1;
        source
            .put("/large", &payload, PutOptions::default())
            .await
            .unwrap();
        let before = destination.content_core().length().await.unwrap();
        let (second, progress) = source
            .mirror_with_progress(
                &destination,
                MirrorOptions {
                    dedup: true,
                    preload: true,
                    progress: true,
                    ..MirrorOptions::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(second.count.change, 1);
        assert_eq!(
            destination.content_core().length().await.unwrap() - before,
            2
        );
        assert_eq!(destination.get("/large").await.unwrap().unwrap(), payload);
        assert!(progress.preloaded);
        assert!(progress.finished);
        assert_eq!(progress.download_progress, 1.0);
    }

    #[tokio::test]
    async fn block_map_read_stream_uses_logical_file_length() {
        let drive = Hyperdrive::memory().await.unwrap();
        let payload = vec![7u8; 4096];
        let entry = drive
            .put_with_write_options(
                "/mapped-stream",
                &payload,
                WriteOptions {
                    put: PutOptions::default(),
                    dedup: false,
                    block_map: true,
                },
            )
            .await
            .unwrap();
        let blob = entry.value.blob.as_ref().unwrap();
        assert!(blob.is_block_map());
        assert!(blob.byte_length < payload.len() as u64);

        let mut stream = drive
            .create_read_stream("/mapped-stream", ReadStreamOptions::default())
            .await
            .unwrap()
            .unwrap();
        let mut streamed = Vec::new();
        while let Some(chunk) = stream.next().await {
            streamed.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(streamed, payload);
    }

    #[tokio::test]
    async fn download_handles_local_data_and_cancellation() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive.put("/a", b"a", PutOptions::default()).await.unwrap();
        drive
            .put("/dir/b", b"b", PutOptions::default())
            .await
            .unwrap();

        assert!(
            drive
                .download("/dir/", ListOptions::default())
                .await
                .unwrap()
                .done()
                .await
                .unwrap()
        );

        drive.clear("/a").await.unwrap();
        let download = drive.download("/a", ListOptions::default()).await.unwrap();
        download.destroy();
        assert!(!download.done().await.unwrap());
    }

    #[tokio::test]
    async fn monitor_exposes_js_shaped_targets_without_background_tasks() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive
            .put(
                "/large",
                &vec![7; BLOB_BLOCK_SIZE + 3],
                PutOptions::default(),
            )
            .await
            .unwrap();

        let mut monitor = drive.monitor(Some("/large")).await.unwrap();
        let snapshot = monitor.snapshot().await.unwrap();
        assert_eq!(snapshot.peers, 0);
        assert_eq!(snapshot.download.target_bytes, BLOB_BLOCK_SIZE as u64 + 3);
        assert_eq!(snapshot.download.target_blocks, 2);
        assert_eq!(snapshot.upload.target_bytes, BLOB_BLOCK_SIZE as u64 + 3);
        assert_eq!(snapshot.upload.target_blocks, 2);
        assert_eq!(snapshot.download.blocks, 0);
        assert_eq!(snapshot.upload.blocks, 0);
        assert_eq!(snapshot.download.percentage, 0.0);
        assert_eq!(snapshot.upload.percentage, 0.0);

        monitor.close();
        assert!(monitor.closed());
        assert!(matches!(
            monitor.snapshot().await,
            Err(Error::MonitorClosed)
        ));
    }

    #[tokio::test]
    async fn close_monitors_closes_every_live_monitor_like_javascript() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive
            .put("/one", b"one", PutOptions::default())
            .await
            .unwrap();
        drive
            .put("/two", b"two", PutOptions::default())
            .await
            .unwrap();
        let mut one = drive.monitor(Some("/one")).await.unwrap();
        let mut two = drive.monitor(Some("/two")).await.unwrap();
        let mut whole = drive.monitor(None).await.unwrap();

        drive.close_monitors().await;
        for monitor in [&mut one, &mut two, &mut whole] {
            assert!(monitor.closed());
            assert!(matches!(
                monitor.snapshot().await,
                Err(Error::MonitorClosed)
            ));
        }

        let after = drive.monitor(Some("/one")).await.unwrap();
        assert!(!after.closed());
        drive.close().await.unwrap();
        assert!(after.closed());
    }

    #[tokio::test]
    async fn watch_filters_changes_by_folder_and_yields_checkouts() {
        let drive = Hyperdrive::memory().await.unwrap();
        let mut watcher = drive.watch("/watched").unwrap();
        let waiting = tokio::spawn(async move {
            tokio::time::timeout(std::time::Duration::from_secs(1), watcher.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        drive
            .put("/other", b"x", PutOptions::default())
            .await
            .unwrap();
        drive
            .put("/watched/file", b"y", PutOptions::default())
            .await
            .unwrap();
        let event = waiting.await.unwrap();
        assert!(event.current.get("/watched/file").await.unwrap().is_some());
        assert!(event.previous.get("/watched/file").await.unwrap().is_none());
        assert!(!event.current.writable().await);
    }

    #[tokio::test]
    async fn checkout_and_snapshot_keep_historical_metadata() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive
            .put("/x", b"old", PutOptions::default())
            .await
            .unwrap();
        let version = drive.version().await.unwrap();
        let checkout = drive.checkout(version).await.unwrap();
        let snapshot = drive.snapshot().await.unwrap();

        drive
            .put("/x", b"new", PutOptions::default())
            .await
            .unwrap();
        drive
            .put("/y", b"later", PutOptions::default())
            .await
            .unwrap();

        assert!(!checkout.writable().await);
        assert!(!snapshot.writable().await);
        assert_eq!(checkout.get("/x").await.unwrap(), Some(b"old".to_vec()));
        assert_eq!(snapshot.get("/x").await.unwrap(), Some(b"old".to_vec()));
        assert_eq!(checkout.get("/y").await.unwrap(), None);
        assert_eq!(drive.get("/x").await.unwrap(), Some(b"new".to_vec()));
    }

    #[tokio::test]
    async fn entries_and_diff_match_file_namespace_semantics() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive.put("/a", b"a", PutOptions::default()).await.unwrap();
        drive
            .put("/b", b"old-b", PutOptions::default())
            .await
            .unwrap();
        let previous = drive.version().await.unwrap();

        drive.delete("/a").await.unwrap();
        drive
            .put("/b", b"new-b", PutOptions::default())
            .await
            .unwrap();
        drive.put("/c", b"c", PutOptions::default()).await.unwrap();

        let entries = drive
            .entries(EntriesOptions {
                gte: Some("/b".into()),
                lt: Some("/d".into()),
                ..EntriesOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.key.as_str())
                .collect::<Vec<_>>(),
            ["/b", "/c"]
        );

        let diff = drive.diff(previous, "/").await.unwrap();
        assert_eq!(diff.len(), 3);
        assert_eq!(diff[0].left.as_ref().map(|entry| entry.key.as_str()), None);
        assert_eq!(
            diff[0].right.as_ref().map(|entry| entry.key.as_str()),
            Some("/a")
        );
        assert_eq!(
            diff[1].left.as_ref().map(|entry| entry.key.as_str()),
            Some("/b")
        );
        assert_eq!(
            diff[1].right.as_ref().map(|entry| entry.key.as_str()),
            Some("/b")
        );
        assert_eq!(
            diff[2].left.as_ref().map(|entry| entry.key.as_str()),
            Some("/c")
        );
        assert_eq!(diff[2].right.as_ref().map(|entry| entry.key.as_str()), None);
    }

    #[tokio::test]
    async fn has_and_clear_all_check_local_blob_availability() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive.put("/a", b"a", PutOptions::default()).await.unwrap();
        drive
            .put("/dir/b", b"b", PutOptions::default())
            .await
            .unwrap();
        assert!(drive.has("/a").await.unwrap());
        assert!(drive.has("/dir/").await.unwrap());

        drive.clear("/a").await.unwrap();
        assert!(!drive.has("/a").await.unwrap());
        assert!(drive.exists("/a").await.unwrap());
        assert!(drive.has("/dir/").await.unwrap());

        drive.clear_all().await.unwrap();
        assert!(!drive.has("/dir/").await.unwrap());
        assert!(drive.exists("/dir/b").await.unwrap());
    }

    #[tokio::test]
    async fn truncate_rewinds_metadata_and_blob_heads_together() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive.put("/a", b"a", PutOptions::default()).await.unwrap();
        let version = drive.version().await.unwrap();
        let blobs = drive.get_blobs_length().await.unwrap();
        drive.put("/b", b"b", PutOptions::default()).await.unwrap();
        assert!(drive.version().await.unwrap() > version);
        assert!(drive.get_blobs_length().await.unwrap() > blobs);

        drive.truncate(version, None).await.unwrap();
        assert_eq!(drive.version().await.unwrap(), version);
        assert_eq!(drive.content_core().length().await.unwrap(), blobs);
        assert_eq!(drive.get("/a").await.unwrap(), Some(b"a".to_vec()));
        assert_eq!(drive.get("/b").await.unwrap(), None);
    }

    #[tokio::test]
    async fn batch_reads_pending_state_and_flushes_atomically() {
        let drive = Hyperdrive::memory().await.unwrap();
        let batch = drive.batch().await.unwrap();
        batch.put("/a", b"a", PutOptions::default()).await.unwrap();
        batch.symlink("/link", "/a", None).await.unwrap();

        assert_eq!(drive.get("/a").await.unwrap(), None);
        assert_eq!(batch.get("/a").await.unwrap(), Some(b"a".to_vec()));
        assert_eq!(batch.entry("/link", true).await.unwrap().unwrap().key, "/a");

        batch.flush().await.unwrap();
        assert_eq!(drive.get("/a").await.unwrap(), Some(b"a".to_vec()));
        assert_eq!(drive.entry("/link", true).await.unwrap().unwrap().key, "/a");
        assert!(matches!(batch.get("/a").await, Err(Error::BatchClosed)));
    }

    #[tokio::test]
    async fn aborted_batch_keeps_eager_blob_but_not_metadata() {
        let drive = Hyperdrive::memory().await.unwrap();
        let before = drive.content_core().length().await.unwrap();
        let batch = drive.batch().await.unwrap();
        batch
            .put("/orphan", b"orphan", PutOptions::default())
            .await
            .unwrap();
        assert!(drive.content_core().length().await.unwrap() > before);
        batch.close().await.unwrap();
        assert_eq!(drive.get("/orphan").await.unwrap(), None);
    }

    #[tokio::test]
    async fn read_options_preserve_js_wait_defaults_and_support_nowait() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive
            .put("/file", b"payload", PutOptions::default())
            .await
            .unwrap();
        assert_eq!(drive.get("/file").await.unwrap(), Some(b"payload".to_vec()));

        assert!(drive.clear("/file").await.unwrap());
        let error = drive
            .get_with_options(
                "/file",
                ReadOptions {
                    wait: false,
                    timeout_ms: 0,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(error, Error::BlockNotAvailable));
    }

    #[tokio::test]
    async fn list_read_options_apply_recursive_ignore() {
        let drive = Hyperdrive::memory().await.unwrap();
        drive
            .put("/keep", b"k", PutOptions::default())
            .await
            .unwrap();
        drive
            .put("/skip/a", b"a", PutOptions::default())
            .await
            .unwrap();
        drive
            .put("/skip/nested/b", b"b", PutOptions::default())
            .await
            .unwrap();

        let entries = drive
            .list_with_options(
                "/",
                ListReadOptions {
                    ignore: vec!["skip".into()],
                    ..ListReadOptions::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            entries
                .into_iter()
                .map(|entry| entry.key)
                .collect::<Vec<_>>(),
            vec!["/keep"]
        );
    }

    #[tokio::test]
    async fn mirror_matches_add_change_remove_equal_and_metadata_only_semantics() {
        let src = Hyperdrive::memory().await.unwrap();
        let dst = Hyperdrive::memory().await.unwrap();
        src.put("/same", b"same", PutOptions::default())
            .await
            .unwrap();
        dst.put("/same", b"same", PutOptions::default())
            .await
            .unwrap();
        src.put("/change", b"new", PutOptions::default())
            .await
            .unwrap();
        dst.put("/change", b"old", PutOptions::default())
            .await
            .unwrap();
        src.put(
            "/meta",
            b"payload",
            PutOptions {
                executable: true,
                metadata: Some(json!({"v": 2})),
            },
        )
        .await
        .unwrap();
        let old_meta = dst
            .put(
                "/meta",
                b"payload",
                PutOptions {
                    executable: false,
                    metadata: Some(json!({"v": 1})),
                },
            )
            .await
            .unwrap();
        dst.put("/remove", b"remove", PutOptions::default())
            .await
            .unwrap();
        src.symlink("/link", "/same", None).await.unwrap();

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let callback_seen = seen.clone();
        let report = src
            .mirror(
                &dst,
                MirrorOptions {
                    include_equals: true,
                    batch: true,
                    on_change: Some(std::sync::Arc::new(move |change| {
                        callback_seen.lock().unwrap().push(change.operation);
                    })),
                    ..MirrorOptions::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(
            report.count,
            MirrorCounts {
                files: 4,
                add: 1,
                remove: 1,
                change: 2
            }
        );
        assert_eq!(dst.get("/same").await.unwrap(), Some(b"same".to_vec()));
        assert_eq!(dst.get("/change").await.unwrap(), Some(b"new".to_vec()));
        assert_eq!(dst.get("/remove").await.unwrap(), None);
        assert_eq!(
            dst.entry("/link", true).await.unwrap().unwrap().key,
            "/same"
        );
        let meta = dst.entry("/meta", false).await.unwrap().unwrap();
        assert!(meta.value.executable);
        assert_eq!(meta.value.metadata, Some(json!({"v": 2})));
        assert_eq!(meta.value.blob, old_meta.value.blob);
        let seen = seen.lock().unwrap();
        assert!(seen.contains(&MirrorOperation::Equal));
        assert!(seen.contains(&MirrorOperation::Remove));
        assert_eq!(
            seen.iter()
                .filter(|op| **op == MirrorOperation::Change)
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn mirror_transformers_stream_into_destination_and_dry_run_is_non_mutating() {
        let src = Hyperdrive::memory().await.unwrap();
        let dst = Hyperdrive::memory().await.unwrap();
        src.put("/x", b"abc", PutOptions::default()).await.unwrap();

        let transformer: MirrorTransformer = std::sync::Arc::new(|_, input| {
            Ok(input
                .map(|chunk| {
                    chunk.map(|bytes| bytes.into_iter().map(|b| b.to_ascii_uppercase()).collect())
                })
                .boxed())
        });
        src.mirror(
            &dst,
            MirrorOptions {
                prune: false,
                transformers: vec![transformer],
                ..MirrorOptions::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(dst.get("/x").await.unwrap(), Some(b"ABC".to_vec()));

        src.put("/later", b"later", PutOptions::default())
            .await
            .unwrap();
        let report = src
            .mirror(
                &dst,
                MirrorOptions {
                    dry_run: true,
                    prune: false,
                    ..MirrorOptions::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(report.count.add, 1);
        assert_eq!(dst.get("/later").await.unwrap(), None);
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

    mod write_stream_accounting {
        use super::*;
        use hypercore::replication::ValueEncoding;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        #[derive(Debug, Default)]
        struct RejectNextWrite(AtomicBool);

        impl ValueEncoding for RejectNextWrite {
            fn encode(
                &self,
                value: &[u8],
            ) -> std::result::Result<Vec<u8>, hypercore::HypercoreError> {
                if self.0.swap(false, Ordering::SeqCst) {
                    return Err(hypercore::HypercoreError::InvalidOperation {
                        context: "injected append rejection".into(),
                    });
                }
                Ok(value.to_vec())
            }

            fn decode(
                &self,
                value: &[u8],
            ) -> std::result::Result<Vec<u8>, hypercore::HypercoreError> {
                Ok(value.to_vec())
            }
        }

        #[tokio::test]
        async fn mapped_and_deduplicated_writes_count_only_successful_input() {
            for dedup in [false, true] {
                let drive = Hyperdrive::memory().await.unwrap();
                let codec = Arc::new(RejectNextWrite::default());
                drive
                    .content
                    .set_value_encoding(Some(codec.clone()))
                    .unwrap();
                let mut writer = drive
                    .create_write_stream_with_options(
                        "/mapped",
                        WriteOptions {
                            block_map: true,
                            dedup,
                            ..WriteOptions::default()
                        },
                    )
                    .await
                    .unwrap();
                writer.write(b"kept").await.unwrap();
                assert_eq!(writer.byte_length, 4);
                codec.0.store(true, Ordering::SeqCst);
                assert!(matches!(writer.write(b"retry-me").await,
                    Err(Error::Hypercore(hypercore::HypercoreError::InvalidOperation { context }))
                    if context == "injected append rejection"));
                assert_eq!(writer.byte_length, 4);
                assert_eq!(writer.map_entries, [(0, 4)]);
                assert_eq!(writer.next_block_index, 1);
                assert_eq!(drive.content.length().await.unwrap(), 1);

                writer.write(b"kept").await.unwrap();
                assert_eq!(writer.byte_length, 8);
                let second = u64::from(!dedup);
                assert_eq!(writer.map_entries, [(0, 4), (second, 4)]);
                assert_eq!(drive.content.length().await.unwrap(), 1 + second);
                writer.write(b"retry-me").await.unwrap();
                writer.write(b"").await.unwrap();
                assert_eq!(writer.byte_length, 16);
                let expected = [(0, 4), (second, 4), (second + 1, 8)];
                assert_eq!(writer.map_entries, expected);
                let blob = writer.finish().await.unwrap().value.blob.unwrap();
                assert!(blob.is_block_map());
                assert_eq!(
                    drive.blob_block_entries(&blob, nowait()).await.unwrap(),
                    expected
                );
                assert_eq!(
                    drive.get("/mapped").await.unwrap().unwrap(),
                    b"keptkeptretry-me"
                );
                assert_eq!(drive.content.length().await.unwrap(), 3 + second);
                drive.close().await.unwrap();
            }
        }

        #[tokio::test]
        async fn failed_write_does_not_publish_rejected_bytes() {
            for prefix in [b"".as_slice(), b"prefix-"] {
                for retry in [false, true] {
                    let drive = Hyperdrive::memory().await.unwrap();
                    let codec = Arc::new(RejectNextWrite::default());
                    drive
                        .content
                        .set_value_encoding(Some(codec.clone()))
                        .unwrap();
                    let mut writer = drive
                        .create_write_stream("/file", PutOptions::default())
                        .await
                        .unwrap();
                    writer.write(prefix).await.unwrap();
                    let accepted_blocks = u64::from(!prefix.is_empty());
                    assert_eq!(drive.content.length().await.unwrap(), accepted_blocks);
                    codec.0.store(true, Ordering::SeqCst);
                    assert!(matches!(writer.write(b"retry-me").await,
                        Err(Error::Hypercore(hypercore::HypercoreError::InvalidOperation { context }))
                        if context == "injected append rejection"));
                    assert_eq!(drive.content.length().await.unwrap(), accepted_blocks);
                    assert!(drive.entry("/file", false).await.unwrap().is_none());
                    let mut expected = prefix.to_vec();
                    if retry {
                        writer.write(b"retry-me").await.unwrap();
                        expected.extend_from_slice(b"retry-me");
                    }
                    writer.write(b"").await.unwrap();
                    let entry = writer.finish().await.unwrap();
                    let blob = entry.value.blob.unwrap();
                    assert_eq!(blob.block_length, accepted_blocks + u64::from(retry));
                    assert_eq!(blob.byte_length, expected.len() as u64);
                    assert_eq!(drive.get("/file").await.unwrap().unwrap(), expected);
                    assert_eq!(drive.content.length().await.unwrap(), blob.block_length);
                    drive.close().await.unwrap();
                }
            }
        }
    }

    mod dedup_hit_length {
        use super::*;

        async fn destination_with_prefix(length: u8) -> Hyperdrive {
            let drive = Hyperdrive::memory().await.unwrap();
            let core = drive.content_core();
            core.append(b"abcdef").await.unwrap();
            core.append(&[0, 1, 0, length]).await.unwrap();
            drive
                .put_entry(
                    "/x",
                    FileValue::file(
                        BlobId {
                            block_offset: 1,
                            block_length: 1,
                            byte_offset: 6,
                            byte_length: 4,
                            block_map: Some(true),
                        },
                        false,
                        None,
                    ),
                )
                .await
                .unwrap();
            assert_eq!(
                drive.get("/x").await.unwrap().unwrap(),
                &b"abcdef"[..usize::from(length)]
            );
            assert_eq!(core.length().await.unwrap(), 2);
            drive
        }

        async fn assert_published_map(drive: &Hyperdrive, payload: &[u8], map: &[u8]) {
            assert_eq!(drive.get("/x").await.unwrap().unwrap(), payload);
            let entry = drive.entry("/x", false).await.unwrap().unwrap();
            let blob = entry.value.blob.unwrap();
            assert!(blob.is_block_map());
            assert_eq!((blob.block_offset, blob.block_length), (2, 1));
            assert_eq!(blob.byte_length, map.len() as u64);
            let core = drive.content_core();
            assert_eq!(core.get(2).await.unwrap().unwrap(), map);
            assert_eq!(core.length().await.unwrap(), 3);
        }

        #[tokio::test]
        async fn writer_overwrites_prefix_with_entire_existing_block() {
            let drive = destination_with_prefix(3).await;
            drive
                .put_with_write_options(
                    "/x",
                    b"abcdef",
                    WriteOptions {
                        dedup: true,
                        ..WriteOptions::default()
                    },
                )
                .await
                .unwrap();
            assert_published_map(&drive, b"abcdef", &[0, 1, 0, 6]).await;
        }

        #[tokio::test]
        async fn mirror_overwrites_prefix_with_entire_existing_block() {
            let destination = destination_with_prefix(3).await;
            let source = Hyperdrive::memory().await.unwrap();
            source
                .put("/x", b"abcdef", PutOptions::default())
                .await
                .unwrap();
            source
                .mirror(
                    &destination,
                    MirrorOptions {
                        dedup: true,
                        ..MirrorOptions::default()
                    },
                )
                .await
                .unwrap();
            assert_published_map(&destination, b"abcdef", &[0, 1, 0, 6]).await;
        }

        #[tokio::test]
        async fn repeated_writes_reuse_full_and_zero_length_references() {
            for length in [6, 0] {
                let drive = destination_with_prefix(length).await;
                let mut writer = drive
                    .create_write_stream_with_options(
                        "/x",
                        WriteOptions {
                            dedup: true,
                            ..WriteOptions::default()
                        },
                    )
                    .await
                    .unwrap();
                writer.write(b"abcdef").await.unwrap();
                writer.write(b"abcdef").await.unwrap();
                writer.finish().await.unwrap();
                assert_published_map(&drive, b"abcdefabcdef", &[0, 2, 0, 6, 0, 6]).await;
            }
        }
    }

    mod map_publication {
        use super::*;

        #[tokio::test]
        async fn dedup_writer_publishes_exactly_sixty_four_map_blocks() {
            let drive = Hyperdrive::memory().await.unwrap();
            drive.put("/x", b"x", PutOptions::default()).await.unwrap();
            let mut writer = drive
                .create_write_stream_with_options(
                    "/x",
                    WriteOptions {
                        dedup: true,
                        ..WriteOptions::default()
                    },
                )
                .await
                .unwrap();
            for _ in 0..524_288 {
                writer.write(b"x").await.unwrap();
            }
            assert_eq!(drive.content_core().length().await.unwrap(), 1);
            let published = writer.finish().await.unwrap();
            assert_eq!(
                published.value.blob.as_ref(),
                Some(&BlobId {
                    block_offset: 1,
                    block_length: 64,
                    byte_offset: 1,
                    byte_length: 1_048_832,
                    block_map: Some(true),
                })
            );
            assert_eq!(drive.entry("/x", false).await.unwrap(), Some(published));

            // Each v0 map has a literal compact count of 8192 and references
            // the original one-byte block 8192 times.
            let mut expected_map = vec![0, 0xfd, 0, 0x20];
            for _ in 0..8192 {
                expected_map.extend_from_slice(&[0, 1]);
            }
            let core = drive.content_core();
            assert_eq!(core.get(0).await.unwrap().unwrap(), b"x");
            for index in 1..65 {
                assert_eq!(core.get(index).await.unwrap().unwrap(), expected_map);
            }
            let info = core.info().await.unwrap();
            assert_eq!(info.length, 65);
            assert_eq!(info.byte_length, 1_048_833);
            assert_eq!(
                drive.get_range("/x", 0, Some(1)).await.unwrap().unwrap(),
                b"xx"
            );
            assert_eq!(
                drive
                    .get_range("/x", 524_286, Some(524_288))
                    .await
                    .unwrap()
                    .unwrap(),
                b"xx"
            );
            assert_eq!(
                drive.get_range("/x", 524_288, None).await.unwrap().unwrap(),
                b""
            );
            drive.close().await.unwrap();
        }

        #[tokio::test]
        async fn dedup_writer_rejects_sixty_fifth_map_without_publishing_and_can_retry() {
            for (last_write, content_length) in [(b"x".as_slice(), 1u64), (b"y".as_slice(), 2)] {
                let drive = Hyperdrive::memory().await.unwrap();
                let original = drive.put("/x", b"x", PutOptions::default()).await.unwrap();
                assert_eq!(
                    original.value.blob.as_ref(),
                    Some(&BlobId {
                        block_offset: 0,
                        block_length: 1,
                        byte_offset: 0,
                        byte_length: 1,
                        block_map: None,
                    })
                );
                let original_version = drive.version().await.unwrap();
                let mut writer = drive
                    .create_write_stream_with_options(
                        "/x",
                        WriteOptions {
                            dedup: true,
                            ..WriteOptions::default()
                        },
                    )
                    .await
                    .unwrap();
                for _ in 0..524_288 {
                    writer.write(b"x").await.unwrap();
                }
                writer.write(last_write).await.unwrap();
                let core = drive.content_core();
                assert_eq!(core.length().await.unwrap(), content_length);

                let result = writer.finish().await;
                assert!(matches!(
                    result,
                    Err(Error::InvalidBlockMap(message)) if message == "block map is too large"
                ));
                assert_eq!(drive.version().await.unwrap(), original_version);
                assert_eq!(drive.entry("/x", false).await.unwrap(), Some(original));
                assert_eq!(drive.get("/x").await.unwrap().unwrap(), b"x");
                assert_eq!(core.get(0).await.unwrap().unwrap(), b"x");
                let info = core.info().await.unwrap();
                assert_eq!(info.length, content_length);
                assert_eq!(info.byte_length, content_length as i64);
                if last_write == b"y" {
                    // The successful write appended this block before finish.
                    assert_eq!(core.get(1).await.unwrap().unwrap(), b"y");
                }

                let retried = drive
                    .put_with_write_options(
                        "/x",
                        b"x",
                        WriteOptions {
                            dedup: true,
                            ..WriteOptions::default()
                        },
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    retried.value.blob.as_ref(),
                    Some(&BlobId {
                        block_offset: content_length,
                        block_length: 1,
                        byte_offset: content_length,
                        byte_length: 4,
                        block_map: Some(true),
                    })
                );
                assert_eq!(drive.entry("/x", false).await.unwrap(), Some(retried));
                assert_eq!(drive.get("/x").await.unwrap().unwrap(), b"x");
                assert_eq!(
                    core.get(content_length).await.unwrap().unwrap(),
                    [0, 1, 0, 1]
                );
                let info = core.info().await.unwrap();
                assert_eq!(info.length, content_length + 1);
                assert_eq!(info.byte_length, content_length as i64 + 4);
                drive.close().await.unwrap();
            }
        }
    }

// PRIVATE ordinary source packet. Invoke once inside Hyperdrive's existing cfg(test) module.
// Tests call public fold_limited. The frozen adapter uses the original full Entry decoder,
// never file_blob or any projected type. No new production hooks or dependencies.
macro_rules! hyperdrive_fold_blob_projection_contracts {
    () => {
        #[cfg(test)]
        mod fold_blob_projection_contracts {
            use crate::{
                core_read_options, BlobId, EntryOptions, Error, FileValue, Hyperdrive,
                PutOptions, ReadOptions, Result, BLOB_BLOCK_SIZE,
            };
            use hyperbee::{prefixed::PrefixedConfig, Hyperbee};

            const PROBE: &str = "/probe";

            // Original a5da58d fold_limited, with only the function name and self receiver
            // adapted. Its full Entry path is unchanged by the production proposal.
            async fn frozen_owned_fold<T>(
                drive: &Hyperdrive,
                name: &str,
                max_bytes: usize,
                initial: T,
                fold: impl FnMut(&mut T, &[u8]),
            ) -> Result<Option<T>> {
                let options = ReadOptions::default();
                let Some(entry) = drive
                    .entry_with_options(
                        name,
                        EntryOptions {
                            follow: false,
                            read: options,
                        },
                    )
                    .await?
                else {
                    return Ok(None);
                };
                let Some(blob) = entry.value.blob else {
                    return Ok(None);
                };
                drive.fold_blob_limited(
                    &blob,
                    max_bytes,
                    core_read_options(options),
                    |_| initial,
                    fold,
                )
                .await
                .map(Some)
            }

            #[derive(Debug)]
            struct Observation {
                value: Result<Option<Vec<u8>>>,
                chunks: Vec<Vec<u8>>,
            }

            fn same_error(expected: &Error, actual: &Error, label: &str) {
                assert_eq!(std::mem::discriminant(actual), std::mem::discriminant(expected), "{label}");
                assert_eq!(actual.to_string(), expected.to_string(), "{label}");
                if let Error::Json(expected) = expected {
                    let Error::Json(actual) = actual else { unreachable!() };
                    assert_eq!(actual.classify(), expected.classify(), "{label}");
                    assert_eq!(actual.line(), expected.line(), "{label}");
                    assert_eq!(actual.column(), expected.column(), "{label}");
                }
            }

            async fn observe(drive: &Hyperdrive, name: &str, limit: usize, frozen: bool) -> Observation {
                let mut chunks = Vec::new();
                let callback = |bytes: &mut Vec<u8>, chunk: &[u8]| {
                    chunks.push(chunk.to_vec());
                    bytes.extend_from_slice(chunk);
                };
                let value = if frozen {
                    frozen_owned_fold(drive, name, limit, Vec::new(), callback).await
                } else {
                    drive.fold_limited(name, limit, Vec::new(), callback).await
                };
                Observation { value, chunks }
            }

            async fn differential(drive: &Hyperdrive, name: &str, limit: usize, label: &str) -> Observation {
                let old = observe(drive, name, limit, true).await;
                let actual = observe(drive, name, limit, false).await;
                match (&old.value, &actual.value) {
                    (Ok(expected), Ok(value)) => assert_eq!(value, expected, "{label}"),
                    (Err(expected), Err(error)) => same_error(expected, error, label),
                    _ => panic!("{label}: old={old:?}, actual={actual:?}"),
                }
                assert_eq!(actual.chunks, old.chunks, "{label}: callback order/partial work");
                actual
            }

            async fn write_raw(drive: &Hyperdrive, name: &str, value: Option<&[u8]>) {
                let bee = Hyperbee::from_hypercore(drive.metadata_core().clone()).unwrap();
                let files = bee.sub(b"files", PrefixedConfig::default());
                files.put(name.as_bytes(), value).await.unwrap();
                // Both borrowed metadata wrappers drop here, before the public read.
            }

            async fn seeded() -> (tempfile::TempDir, Hyperdrive, BlobId) {
                let directory = tempfile::Builder::new().prefix("fold-blob-contract.").tempdir().unwrap();
                let drive = Hyperdrive::create(directory.path().join("drive")).await.unwrap();
                let entry = drive.put("/seed", b"abc", PutOptions::default()).await.unwrap();
                (directory, drive, entry.value.blob.unwrap())
            }

            fn row(blob: &str, metadata: &[u8]) -> Vec<u8> {
                let mut raw = format!("{{\"executable\":false,\"linkname\":null,\"blob\":{blob},\"metadata\":").into_bytes();
                raw.extend_from_slice(metadata);
                raw.push(b'}');
                raw
            }

            fn extra(mut raw: Vec<u8>, name_and_value: &str) -> Vec<u8> {
                assert_eq!(raw.pop(), Some(b'}'));
                raw.push(b',');
                raw.extend_from_slice(name_and_value.as_bytes());
                raw.push(b'}');
                raw
            }

            async fn check_raw(drive: &Hyperdrive, raw: &[u8], limit: usize, label: &str) -> Observation {
                write_raw(drive, PROBE, Some(raw)).await;
                let version = drive.version().await.unwrap();
                let json_invalid = match serde_json::from_slice::<FileValue>(raw) {
                    Ok(expected) => {
                        let entry = drive.entry(PROBE, false).await.unwrap().unwrap();
                        assert_eq!(entry.key, PROBE, "{label}");
                        assert_eq!(entry.value, expected, "{label}: ALL owned fields");
                        false
                    }
                    Err(expected) => {
                        let actual = drive.entry(PROBE, false).await.unwrap_err();
                        same_error(&Error::Json(expected), &actual, label);
                        true
                    }
                };
                let actual = differential(drive, PROBE, limit, label).await;
                if json_invalid {
                    assert!(matches!(&actual.value, Err(Error::Json(_))), "{label}");
                    assert!(actual.chunks.is_empty(), "{label}: JSON must precede callbacks");
                }
                assert_eq!(drive.version().await.unwrap(), version, "{label}: read-only operation");
                actual
            }

            #[tokio::test]
            async fn public_fold_keeps_filevalue_fields_options_duplicates_and_sequences() {
                let (directory, drive, blob) = seeded().await;
                let b = serde_json::to_string(&blob).unwrap();
                let canonical = row(&b, b"null");
                let mut cases: Vec<(String, Vec<u8>)> = vec![
                    ("canonical".into(), canonical.clone()),
                    ("required-only".into(), br#"{"executable":false}"#.to_vec()),
                    ("missing-options".into(), format!("{{\"executable\":false,\"blob\":{b}}}").into_bytes()),
                    ("all-null-options".into(), row("null", b"null")),
                    ("link-with-live-blob-no-follow".into(), format!(r#"{{"metadata":{{"x":1}},"blob":{b},"linkname":"../missing\u0000","executable":true}}"#).into_bytes()),
                    ("full-sequence".into(), format!("[true,null,{b},{{\"k\":[1,null]}}]").into_bytes()),
                    ("null-sequence".into(), b"[false,null,null,null]".to_vec()),
                    ("short-sequence".into(), b"[false]".to_vec()),
                    ("long-sequence".into(), b"[false,null,null,null,0]".to_vec()),
                    ("missing-required".into(), b"{}".to_vec()),
                    ("root-null".into(), b"null".to_vec()),
                    ("root-string".into(), br#""file""#.to_vec()),
                    ("root-number".into(), b"4".to_vec()),
                    ("root-bool".into(), b"false".to_vec()),
                    ("empty-document".into(), Vec::new()),
                    ("whitespace-document".into(), b" \t\r\n".to_vec()),
                    ("early-bool-error".into(), br#"{"executable":0,"metadata":1e400}"#.to_vec()),
                    ("early-metadata-error".into(), br#"{"metadata":1e400,"executable":0}"#.to_vec()),
                    ("duplicate-null-blob".into(), format!("{{\"executable\":false,\"blob\":null,\"blob\":{b}}}").into_bytes()),
                    ("escaped-duplicate-null-blob".into(), format!(r#"{{"executable":false,"blob":null,"bl\u006fb":{b}}}"#).into_bytes()),
                    ("invalid-link-surrogate".into(), format!(r#"{{"executable":false,"blob":{b},"linkname":"\uD800"}}"#).into_bytes()),
                ];
                let mut invalid_link = format!("{{\"executable\":false,\"blob\":{b},\"linkname\":\"").into_bytes();
                invalid_link.push(0xff);
                invalid_link.extend_from_slice(b"\"}");
                cases.push(("invalid-link-UTF8".into(), invalid_link));
                let mut leading_space = b" \t\r\n".to_vec();
                leading_space.extend_from_slice(&canonical);
                cases.push(("leading-JSON-whitespace".into(), leading_space));
                for (name, value) in [
                    ("executable", "false"), (r"ex\u0065cutable", "true"),
                    ("linkname", "null"), (r"linkn\u0061me", "\"target\""),
                    ("blob", "null"), (r"bl\u006fb", &b),
                    ("metadata", "null"), (r"metad\u0061ta", "{}"),
                ] {
                    cases.push((format!("duplicate-{name}"), extra(canonical.clone(), &format!("\"{name}\":{value}"))));
                }
                for bad in ["null", "0", "\"false\"", "[]", "{}"] {
                    cases.push((format!("executable-{bad}"), format!("{{\"executable\":{bad},\"blob\":null}}").into_bytes()));
                }
                for bad in ["false", "3", "[]", "{}"] {
                    cases.push((format!("linkname-{bad}"), format!("{{\"executable\":false,\"linkname\":{bad},\"blob\":{b}}}").into_bytes()));
                }
                for bad in ["false", "0", "\"blob\"", "{}", "[]"] {
                    cases.push((format!("blob-{bad}"), row(bad, b"null")));
                }
                for field in ["blockOffset", "byteOffset", "blockLength", "byteLength"] {
                    for bad in ["-1", "0.5", "\"1\"", "null", "18446744073709551616"] {
                        // Preserve the exact invalid numeric token: a Value round-trip
                        // could turn a too-wide integer into a floating-point spelling.
                        let fields = [("blockOffset", blob.block_offset), ("byteOffset", blob.byte_offset),
                            ("blockLength", blob.block_length), ("byteLength", blob.byte_length)];
                        let encoded = fields.iter().map(|(name, value)| {
                            format!("\"{name}\":{}", if *name == field { bad.to_owned() } else { value.to_string() })
                        }).collect::<Vec<_>>().join(",");
                        cases.push((format!("{field}-{bad}"), row(&format!("{{{encoded}}}"), b"null")));
                    }
                }
                for value in ["null", "false", "true", "0", "\"false\""] {
                    let mut raw_blob = b.clone();
                    assert_eq!(raw_blob.pop(), Some('}'));
                    raw_blob.push_str(&format!(",\"blockMap\":{value}}}"));
                    cases.push((format!("block-map-{value}"), row(&raw_blob, b"null")));
                }
                let duplicate_map = format!("{{\"blockOffset\":0,\"byteOffset\":0,\"blockLength\":1,\"byteLength\":3,\"blockMap\":null,\"blockM\\u0061p\":false}}");
                cases.push(("duplicate-null-blockMap".into(), row(&duplicate_map, b"null")));
                let short_blob = format!("[{},{},{},{}]", blob.block_offset, blob.byte_offset, blob.block_length, blob.byte_length);
                cases.push(("blob-sequence-default-map".into(), row(&short_blob, b"null")));
                cases.push(("blob-short-sequence".into(), row("[0,0,1]", b"null")));
                cases.push(("blob-long-sequence".into(), row("[0,0,1,3,null,0]", b"null")));
                // BEGIN single-pass competing field errors
                let long_note = format!("\"{}\"", "x".repeat(65_553));
                let bad_metadata = ["{\"note\":", long_note.as_str(), ",\"bad\":[0,]}"].concat();
                cases.extend([
                    ("large-metadata-error-before-bool".into(), format!("{{\"metadata\":{bad_metadata},\"executable\":0,\"blob\":{b}}}").into_bytes()),
                    ("bool-error-before-large-metadata".into(), format!("{{\"executable\":0,\"metadata\":{bad_metadata},\"blob\":{b}}}").into_bytes()),
                    ("link-before-blob-and-metadata-errors".into(), format!("{{\"executable\":false,\"linkname\":0,\"blob\":false,\"metadata\":{bad_metadata}}}").into_bytes()),
                    ("blob-before-link-and-metadata-errors".into(), format!("{{\"executable\":false,\"blob\":false,\"linkname\":0,\"metadata\":{bad_metadata}}}").into_bytes()),
                    ("missing-executable-after-private-metadata".into(), format!("{{\"metadata\":{{\"$serde_json::private::Number\":null,\"later\":0}},\"blob\":{b}}}").into_bytes()),
                ]);
                // END single-pass competing field errors
                for (label, raw) in cases {
                    check_raw(&drive, &raw, 3, &label).await;
                }
                let mixed = format!(r#"{{"executable":true,"linkname":"/not-followed","blob":{b},"metadata":null}}"#);
                let observed = check_raw(&drive, mixed.as_bytes(), 3, "mixed link/blob literal").await;
                assert_eq!(observed.value.unwrap(), Some(b"abc".to_vec()));
                assert_eq!(observed.chunks, [b"abc".to_vec()]);
                drive.close().await.unwrap();
                drop(drive);
                directory.close().unwrap();
            }

            #[tokio::test]
            async fn public_fold_keeps_metadata_numbers_utf8_depth_and_unknown_semantics() {
                let (directory, drive, blob) = seeded().await;
                let b = serde_json::to_string(&blob).unwrap();
                for metadata in [
                    "null", "true", "false", "0", "-0", "-0.0", "1e-400", "1e308", "1e400",
                    "18446744073709551616", "-9223372036854775809", "[1,true,null,{\"k\":[]}]",
                    r#""Caf\u00e9 \uD834\uDD1E""#, r#""\uD800""#, r#""\x""#,
                    r#"{"k":1,"k":2}"#, r#"{"k":1e400,"k":0}"#,
                    r#"{"k":0,"k":1e400}"#, r#"{"\u006b":[true],"k":null}"#,
                    r#"{"$serde_json::private::Number":"1e400"}"#,
                    r#"{"$serde_json::private::Number":3}"#,
                    r#"{"$serde_json::private::RawValue":"{]"}"#,
                    r#"{"nested":[{"$serde_json::private::RawValue":null}]}"#,
                    r#"{"\u0024serde_json::private::Number":false}"#,
                ] {
                    check_raw(&drive, &row(&b, metadata.as_bytes()), 3, metadata).await;
                }
                for metadata in [b"\"\xff\"".as_slice(), b"{\"\xff\":0}", b"\"bad\x01control\""] {
                    let raw = row(&b, metadata);
                    assert!(serde_json::from_slice::<FileValue>(&raw).is_err());
                    check_raw(&drive, &raw, 3, "invalid UTF8/control metadata").await;
                }
                // Unknown ROOT values deliberately use the legacy IgnoredAny grammar.
                let unknown_huge = extra(row(&b, b"null"), r#""unknown":1e400,"unknown":{"k":1e400}"#);
                assert!(serde_json::from_slice::<FileValue>(&unknown_huge).is_ok());
                assert_eq!(check_raw(&drive, &unknown_huge, 3, "unknown overflow accepted").await.value.unwrap(), Some(b"abc".to_vec()));
                let metadata_huge = row(&b, b"1e400");
                assert!(serde_json::from_slice::<FileValue>(&metadata_huge).is_err());
                check_raw(&drive, &metadata_huge, 3, "metadata overflow rejected").await;
                // BEGIN single-pass first-key and replay corpus
                // Metadata acceptance/errors are selected by the ACTUAL owned Value
                // feature context. Do not infer an optional feature was executed.
                let long_note = format!("\"{}\"", "x".repeat(65_553));
                for token in ["$serde_json::private::Number", "$serde_json::private::RawValue"] {
                    for key in [format!("\"{token}\""), format!("\"\\u0024{}\"", &token[1..])] {
                        for payload in ["null", "0", "1e400", "[]", "{}",
                            r#""1""#, r#""01""#, r#""1e400""#, r#""{]""#, r#""{\"k\":1}""#] {
                            // Literal first, later, and duplicate decoded keys. A Value
                            // construction/serialization would erase these distinctions.
                            for metadata in [
                                format!("{{{key}:{payload}}}"),
                                format!("{{\"ordinary\":0,{key}:{payload}}}"),
                                format!("{{{key}:{payload},{key}:\"2\"}}"),
                            ] {
                                check_raw(&drive, &row(&b, metadata.as_bytes()), 3,
                                    &format!("private key ordering {key} payload {payload}")).await;
                            }
                        }
                        for payload in [r#""1""#, "null"] {
                            // Owned special-first branches may stop after one value.
                            // The ORIGINAL outer JSON parser, not an adapter drain,
                            // chooses comma/EOF/extra-entry and competing-value errors.
                            for suffix in [",\"later\":0}", ",}", ",\"later\"",
                                ",\"later\":", ",\"later\":0", ",\"later\":1e400}",
                                ",\n\"later\": [\n0,]}"] {
                                let metadata = format!("{{{key}:{payload}{suffix}");
                                check_raw(&drive, &row(&b, metadata.as_bytes()), 3,
                                    &format!("private first with tail {key}/{payload}/{suffix}")).await;
                            }
                        }
                        for metadata in [
                            format!("{{{key}"), format!("{{{key}:"),
                            format!("{{{key}:\"1"), format!("{{{key} \"1\"}}"),
                        ] {
                            // Do not let row's final root brace conceal true EOF.
                            let mut raw = row(&b, metadata.as_bytes());
                            assert_eq!(raw.pop(), Some(b'}'));
                            check_raw(&drive, &raw, 3,
                                &format!("private first competing key/value EOF {key}")).await;
                        }
                    }
                    for nested in [
                        format!("{{\"{token}\":\"1\",\"later\":0}}"),
                        format!("{{\"ordinary\":0,\"{token}\":\"1\"}}"),
                        format!("{{\"{token}\":null,\"later\":1e400}}"),
                    ] {
                        let metadata = ["{\"note\":", long_note.as_str(),
                            ",\"nested\":[", nested.as_str(), "],\"tail\":0}"].concat();
                        check_raw(&drive, &row(&b, metadata.as_bytes()), 3,
                            "nested private map after large ordinary prefix").await;
                    }
                    let unknown = extra(row(&b, b"null"),
                        &format!("\"unknown\":{{\"{token}\":1e400,\"later\":0}}"));
                    // The root field is IgnoredAny, NOT metadata/Value classification.
                    check_raw(&drive, &unknown, 3, "private token in unknown ROOT field").await;
                }
                for number in [
                    "18446744073709551616".to_owned(), "-9223372036854775809".to_owned(),
                    "9".repeat(180), "9".repeat(400), "1e400".to_owned(), "1e-400".to_owned(),
                ] {
                    // With arbitrary_precision these can arrive as NumberDeserializer
                    // virtual maps without a literal object or extra JSON depth entry.
                    check_raw(&drive, &row(&b, number.as_bytes()), 3,
                        "wide numeric value: actual feature-dependent owned oracle").await;
                }
                for depth in [120, 124, 125, 126, 127, 128, 129] {
                    let first_number = r#"{"$serde_json::private::Number":"1"}"#;
                    let nested = format!("{}{}{}", "[".repeat(depth), first_number, "]".repeat(depth));
                    check_raw(&drive, &row(&b, nested.as_bytes()), 3,
                        &format!("private subtree same enclosing depth {depth}")).await;
                    let raw_inner = format!("{}0{}", "[".repeat(depth), "]".repeat(depth));
                    let string_payload = serde_json::to_string(&raw_inner).unwrap();
                    let metadata = format!("{{\"$serde_json::private::RawValue\":{string_payload}}}");
                    // Actual Value retains its own embedded-JSON parsing when enabled.
                    // This does not claim literal zero reparsing or enabled-feature runs.
                    check_raw(&drive, &row(&b, metadata.as_bytes()), 3,
                        &format!("raw owned embedded depth boundary {depth}")).await;
                }
                // END single-pass first-key and replay corpus
                let mut accepted_depth = false;
                let mut rejected_depth = false;
                for depth in [0, 1, 8, 32, 64, 96, 120, 124, 125, 126, 127, 128, 129, 160] {
                    let nested = format!("{}0{}", "[".repeat(depth), "]".repeat(depth));
                    let raw = row(&b, nested.as_bytes());
                    if serde_json::from_slice::<FileValue>(&raw).is_ok() { accepted_depth = true; }
                    else { rejected_depth = true; }
                    check_raw(&drive, &raw, 3, &format!("metadata depth {depth}")).await;
                    let unknown = extra(row(&b, b"null"), &format!("\"unknown\":{nested}"));
                    check_raw(&drive, &unknown, 3, &format!("unknown depth {depth}")).await;
                }
                assert!(accepted_depth && rejected_depth, "exercise BOTH sides of actual enclosing depth limit");
                drive.close().await.unwrap();
                drop(drive);
                directory.close().unwrap();
            }

            #[tokio::test]
            async fn public_fold_finishes_json_before_none_limits_and_content_errors() {
                let (directory, drive, blob) = seeded().await;
                let b = serde_json::to_string(&blob).unwrap();
                // A normally closed content session gives a deterministic real read error,
                // without a missing-block wait, fault codec, hook or timeout.
                drive.content_core().close().await.unwrap();
                for blob_json in ["null", b.as_str()] {
                    for metadata in ["1e400", r#"{"k":0,"k":1e400}"#, "[0,]"] {
                        let raw = row(blob_json, metadata.as_bytes());
                        let result = check_raw(&drive, &raw, 0, "late metadata precedes None/limit/content").await;
                        assert!(matches!(&result.value, Err(Error::Json(_))));
                        assert!(result.chunks.is_empty());
                    }
                    for suffix in [b" false".as_slice(), b"\nfalse", b"\xff", b" {}"] {
                        let mut raw = row(blob_json, b"null");
                        raw.extend_from_slice(suffix);
                        assert!(serde_json::from_slice::<FileValue>(&raw).is_err());
                        check_raw(&drive, &raw, 0, "trailing bytes precede all blob work").await;
                    }
                    let mut raw = row(blob_json, b"null");
                    raw.extend_from_slice(b" \r\n\t");
                    let result = check_raw(&drive, &raw, 0, "legal trailing whitespace").await;
                    if blob_json == "null" { assert_eq!(result.value.unwrap(), None); }
                    else { assert!(matches!(&result.value, Err(Error::ResourceLimit(_)))); }
                    assert!(result.chunks.is_empty());
                }
                // BEGIN single-pass large suffix and end checks
                let long_note = format!("\"{}\"", "x".repeat(65_553));
                let large_valid = ["{\"note\":", long_note.as_str(), "}"].concat();
                let large_bad = ["{\"note\":", long_note.as_str(), ",\"late\":[0,]}"].concat();
                for blob_json in ["null", b.as_str()] {
                    let bad = check_raw(&drive, &row(blob_json, large_bad.as_bytes()), 0,
                        "large valid prefix then syntax error before None/limit/closed content").await;
                    assert!(matches!(&bad.value, Err(Error::Json(_))));
                    assert!(bad.chunks.is_empty());
                    for suffix in [b" false".as_slice(), b"\n{}", b"\xff"] {
                        let mut raw = row(blob_json, large_valid.as_bytes());
                        raw.extend_from_slice(suffix);
                        let bad = check_raw(&drive, &raw, 0,
                            "complete large JSON then trailing second token before blob work").await;
                        assert!(matches!(&bad.value, Err(Error::Json(_))));
                        assert!(bad.chunks.is_empty());
                    }
                }
                // END single-pass large suffix and end checks
                let over_limit = check_raw(&drive, &row(&b, b"null"), 2, "limit before closed content").await;
                assert!(matches!(&over_limit.value, Err(Error::ResourceLimit(_))));
                assert!(over_limit.chunks.is_empty());
                let fetch = check_raw(&drive, &row(&b, b"null"), 3, "closed content after valid complete metadata").await;
                assert!(matches!(&fetch.value, Err(Error::Hypercore(_))));
                assert!(fetch.chunks.is_empty());
                drive.close().await.unwrap();
                drop(drive);
                directory.close().unwrap();
            }

            #[tokio::test]
            async fn public_fold_keeps_owned_metadata_fetch_and_path_error_order() {
                let (directory, drive, _) = seeded().await;
                assert_eq!(differential(&drive, "/missing", 0, "missing entry").await.value.unwrap(), None);
                write_raw(&drive, PROBE, None).await;
                let deleted = differential(&drive, PROBE, 0, "raw None skips decoder").await;
                assert_eq!(deleted.value.unwrap(), None);
                assert!(deleted.chunks.is_empty());
                // Public owned core append creates an ordinary malformed latest metadata
                // root. This is confined to this disposable fixture, with no read hooks.
                drive.metadata_core().append(&[0xff]).await.unwrap();
                let entry_error = drive.entry(PROBE, false).await.unwrap_err();
                let result = differential(&drive, PROBE, 0, "metadata fetch error before decoder/limit").await;
                same_error(&entry_error, result.value.as_ref().unwrap_err(), "metadata fetch");
                assert!(matches!(&result.value, Err(Error::Hyperbee(_))));
                assert!(result.chunks.is_empty());
                // Also preserve the full Entry path's exact ordering when an invalid name
                // and the damaged tree are simultaneously present.
                for name in ["/", "/../../outside"] {
                    let expected = drive.entry(name, false).await.unwrap_err();
                    let actual = differential(&drive, name, 0, "path/fetch ordering").await;
                    same_error(&expected, actual.value.as_ref().unwrap_err(), name);
                    assert!(actual.chunks.is_empty());
                }
                drive.close().await.unwrap();
                drop(drive);
                directory.close().unwrap();
            }

            #[tokio::test]
            async fn public_fold_keeps_blob_callbacks_partial_work_and_map_preflight() {
                let directory = tempfile::Builder::new().prefix("fold-blob-contract.").tempdir().unwrap();
                let drive = Hyperdrive::create(directory.path().join("drive")).await.unwrap();
                // Existing Hyperblobs v0 map recipe, retained from the old limited_fold
                // controls: repeated references and a zero-length mapped slice.
                for bytes in [b"abc".as_slice(), b"defgh", &[0, 3, 1, 2, 0, 3, 1, 0], &[0, 2, 0, 1, 1, 3], &[1]] {
                    drive.content_core().append(bytes).await.unwrap();
                }
                let rich = Some(serde_json::json!({"note":"x".repeat(65_553),"nested":[true,null,{"k":"é"}]}));
                let mapped = BlobId { block_offset: 2, byte_offset: 999, block_length: 2, byte_length: 14, block_map: Some(true) };
                drive.put_entry(PROBE, FileValue::file(mapped.clone(), true, rich.clone())).await.unwrap();
                let result = differential(&drive, PROBE, 9, "mapped literal output/order").await;
                assert_eq!(result.value.unwrap(), Some(b"deabcadef".to_vec()));
                assert_eq!(result.chunks, [b"de".to_vec(), b"abc".to_vec(), Vec::new(), b"a".to_vec(), b"def".to_vec()]);
                assert_eq!(drive.get_limited(PROBE, 9).await.unwrap(), Some(b"deabcadef".to_vec()));
                let limited = differential(&drive, PROBE, 8, "mapped length preflight").await;
                assert!(matches!(&limited.value, Err(Error::ResourceLimit(_))));
                assert!(limited.chunks.is_empty());
                let mut malformed_map = mapped;
                malformed_map.block_offset = 3; // valid first map, malformed second version.
                drive.put_entry(PROBE, FileValue::file(malformed_map, false, rich.clone())).await.unwrap();
                let malformed = differential(&drive, PROBE, 9, "complete map preflight before callback").await;
                assert!(matches!(&malformed.value, Err(Error::InvalidBlockMap(_))));
                assert!(malformed.chunks.is_empty());
                let short = BlobId { block_offset: 0, byte_offset: 999, block_length: 2, byte_length: 9, block_map: None };
                drive.put_entry(PROBE, FileValue::file(short, false, rich)).await.unwrap();
                let partial = differential(&drive, PROBE, 9, "short content retains partial callbacks then error").await;
                assert!(matches!(&partial.value, Err(Error::InvalidBlockMap(_))));
                assert_eq!(partial.chunks, [b"abc".to_vec(), b"defgh".to_vec()]);
                drive.close().await.unwrap();
                drop(drive);
                directory.close().unwrap();
            }

            #[tokio::test]
            async fn public_fold_keeps_large_metadata_typed_entries_and_owned_reopen() {
                let directory = tempfile::Builder::new().prefix("fold-blob-contract.").tempdir().unwrap();
                let path = directory.path().join("drive");
                let drive = Hyperdrive::create(&path).await.unwrap();
                let payload: Vec<u8> = (0..65_553).map(|i| ((i * 17 + 91) & 255) as u8).collect();
                let metadata = serde_json::json!({"note":"x".repeat(65_553),"é":[true,null,-0.0,{"a":"𝄞"} ]});
                let entry = drive.put("/file", &payload, PutOptions { executable: true, metadata: Some(metadata.clone()), ..PutOptions::default() }).await.unwrap();
                assert!(entry.value.executable);
                assert_eq!(entry.value.linkname, None);
                assert_eq!(entry.value.metadata, Some(metadata));
                let before = drive.entry("/file", false).await.unwrap().unwrap();
                assert_eq!(before, entry);
                let result = differential(&drive, "/dir/../file", payload.len(), "healthy normalized large metadata").await;
                assert_eq!(result.value.unwrap(), Some(payload.clone()));
                assert_eq!(result.chunks, [payload[..BLOB_BLOCK_SIZE].to_vec(), payload[BLOB_BLOCK_SIZE..].to_vec()]);
                assert_eq!(drive.entry("/file", false).await.unwrap().unwrap(), before);
                drive.put("/empty", b"", PutOptions::default()).await.unwrap();
                drive.symlink("/link", "/file", None).await.unwrap();
                assert_eq!(drive.fold_limited("/empty", 0, 17, |_, _| panic!("empty file callback")).await.unwrap(), Some(17));
                assert_eq!(drive.fold_limited("/link", 0, 17, |_, _| panic!("link must not follow")).await.unwrap(), None);
                drive.close().await.unwrap();
                drop(drive);
                let reopened = Hyperdrive::create(&path).await.unwrap();
                assert_eq!(reopened.entry("/file", false).await.unwrap().unwrap(), before);
                let result = differential(&reopened, "/file", payload.len(), "closed/reopened owned fixture").await;
                assert_eq!(result.value.unwrap(), Some(payload));
                reopened.close().await.unwrap();
                drop(reopened);
                directory.close().unwrap();
            }
        }
    };
}

    hyperdrive_fold_blob_projection_contracts!();
}
