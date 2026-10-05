use serde::{Deserialize, Serialize};

/// The Hyperblobs identifier stored in each Hyperdrive metadata entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlobId {
    pub block_offset: u64,
    pub byte_offset: u64,
    pub block_length: u64,
    pub byte_length: u64,
    /// Present and true for Hyperblobs block-map/dedup entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_map: Option<bool>,
}

impl BlobId {
    pub fn is_block_map(&self) -> bool {
        self.block_map == Some(true)
    }
}

/// JSON value encoded in the `files\0` Hyperbee sub-database.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileValue {
    pub executable: bool,
    pub linkname: Option<String>,
    pub blob: Option<BlobId>,
    pub metadata: Option<serde_json::Value>,
}

impl FileValue {
    pub fn file(blob: BlobId, executable: bool, metadata: Option<serde_json::Value>) -> Self {
        Self {
            executable,
            linkname: None,
            blob: Some(blob),
            metadata,
        }
    }

    pub fn symlink(linkname: String, metadata: Option<serde_json::Value>) -> Self {
        Self {
            executable: false,
            linkname: Some(linkname),
            blob: None,
            metadata,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub seq: u64,
    pub key: String,
    pub value: FileValue,
}

/// Missing-data policy used by Hyperdrive read operations.
///
/// JavaScript Hyperdrive defaults to waiting indefinitely for remote blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadOptions {
    pub wait: bool,
    /// Maximum wait in milliseconds. Zero means no timeout.
    pub timeout_ms: u64,
}

impl Default for ReadOptions {
    fn default() -> Self {
        Self {
            wait: true,
            timeout_ms: 0,
        }
    }
}

/// Entry lookup controls matching `drive.entry(path, { follow, wait, timeout })`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EntryOptions {
    pub follow: bool,
    pub read: ReadOptions,
}

/// List controls including JavaScript Hyperdrive's recursive ignore and wait policy.
#[derive(Clone, Debug)]
pub struct ListReadOptions {
    pub recursive: bool,
    pub ignore: Vec<String>,
    pub read: ReadOptions,
}

impl Default for ListReadOptions {
    fn default() -> Self {
        Self {
            recursive: true,
            ignore: Vec::new(),
            read: ReadOptions::default(),
        }
    }
}

/// Remote-head update controls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UpdateOptions {
    /// `None` follows active `finding_peers` guards, like Hypercore/Hyperdrive JS.
    pub wait: Option<bool>,
    /// Maximum wait in milliseconds. Zero means no timeout.
    pub timeout_ms: u64,
}

#[derive(Clone, Debug, Default)]
pub struct PutOptions {
    pub executable: bool,
    pub metadata: Option<serde_json::Value>,
}

/// Extended Hyperblobs writer controls. `dedup` implies a v0 block map,
/// matching JavaScript Hyperblobs.
#[derive(Clone, Debug, Default)]
pub struct WriteOptions {
    pub put: PutOptions,
    pub dedup: bool,
    pub block_map: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct ListOptions {
    pub recursive: bool,
}

impl Default for ListOptions {
    fn default() -> Self {
        Self { recursive: true }
    }
}

/// Sorted Hyperdrive entry range, matching Hyperbee's `gt`/`gte`/`lt`/`lte`
/// bounds after the `files\0` sub-encoding has been removed.
#[derive(Clone, Debug, Default)]
pub struct EntriesOptions {
    pub gt: Option<String>,
    pub gte: Option<String>,
    pub lt: Option<String>,
    pub lte: Option<String>,
    pub reverse: bool,
    pub limit: Option<usize>,
}

/// One shallow metadata difference between the current drive and a checkout.
#[derive(Clone, Debug, PartialEq)]
pub struct DiffEntry {
    pub left: Option<Entry>,
    pub right: Option<Entry>,
}

/// Combined range, missing-data and ignore controls for `drive.entries()`.
#[derive(Clone, Debug, Default)]
pub struct EntriesReadOptions {
    pub range: EntriesOptions,
    pub ignore: Vec<String>,
    pub read: ReadOptions,
}

/// Inclusive byte-range options for a streaming file read.
#[derive(Clone, Debug)]
pub struct ReadStreamOptions {
    pub start: u64,
    pub end: Option<u64>,
    /// When set, overrides `end`, matching JavaScript Hyperdrive.
    pub length: Option<u64>,
    /// Maximum chunk yielded by the Rust stream facade.
    pub chunk_size: usize,
}

impl Default for ReadStreamOptions {
    fn default() -> Self {
        Self {
            start: 0,
            end: None,
            length: None,
            chunk_size: 64 * 1024,
        }
    }
}

/// Operation emitted while mirroring one Hyperdrive into another.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MirrorOperation {
    Add,
    Remove,
    Change,
    Equal,
}

/// One mirror decision, equivalent to a `mirror-drive` iterator item.
#[derive(Clone, Debug, PartialEq)]
pub struct MirrorChange {
    pub operation: MirrorOperation,
    pub key: String,
    pub bytes_removed: u64,
    pub bytes_added: u64,
}

/// Aggregate mirror counters.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MirrorCounts {
    pub files: u64,
    pub add: u64,
    pub remove: u64,
    pub change: u64,
}

/// Final mirror result. Individual changes can also be observed incrementally
/// through `MirrorOptions::on_change` without retaining them all in memory.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MirrorReport {
    pub count: MirrorCounts,
    pub bytes_removed: u64,
    pub bytes_added: u64,
}

/// Point-in-time `mirror-drive` transfer progress. Values are sampled from the
/// source Hyperblobs replication counters; no background timer is required.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MirrorProgressSnapshot {
    pub preloaded: bool,
    pub finished: bool,
    pub peers: usize,
    pub downloaded_bytes: u64,
    pub downloaded_blocks: u64,
    pub download_speed: f64,
    /// Fraction in the inclusive range 0.0..=1.0, matching mirror-drive's
    /// `downloadProgress` semantics (capped below 1 until finished).
    pub download_progress: f64,
    pub uploaded_bytes: u64,
    pub uploaded_blocks: u64,
    pub upload_speed: f64,
}

/// Streaming content transformer used by `Hyperdrive::mirror`.
pub type MirrorTransformer = std::sync::Arc<
    dyn Fn(
            &str,
            futures::stream::BoxStream<'static, crate::Result<Vec<u8>>>,
        ) -> crate::Result<futures::stream::BoxStream<'static, crate::Result<Vec<u8>>>>
        + Send
        + Sync,
>;

pub type MirrorFilter = std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>;
pub type MirrorMetadataEquals = std::sync::Arc<
    dyn Fn(Option<&serde_json::Value>, Option<&serde_json::Value>) -> bool + Send + Sync,
>;
pub type MirrorChangeCallback = std::sync::Arc<dyn Fn(&MirrorChange) + Send + Sync>;
pub type MirrorProgressCallback = std::sync::Arc<dyn Fn(&MirrorProgressSnapshot) + Send + Sync>;

/// Rust mirror options corresponding to the meaningful `mirror-drive` controls.
pub struct MirrorOptions {
    pub prefixes: Vec<String>,
    pub dry_run: bool,
    pub prune: bool,
    pub include_equals: bool,
    pub batch: bool,
    /// Optional explicit paths. When set, normal prefix traversal is skipped.
    pub entries: Option<Vec<String>>,
    /// Paths to exclude recursively.
    pub ignore: Vec<String>,
    pub filter: Option<MirrorFilter>,
    pub metadata_equals: Option<MirrorMetadataEquals>,
    pub transformers: Vec<MirrorTransformer>,
    /// Enable content-defined Rabin chunking plus Hyperblobs v0 block-map
    /// deduplication, matching `mirror-drive`'s `dedup` option.
    pub dedup: bool,
    /// Preload source blob ranges before mutation. JavaScript mirror-drive
    /// defaults this to true for Hyperdrive-like sources and destinations.
    pub preload: bool,
    /// Collect source transfer progress while mirroring. A progress callback
    /// also enables collection even when this flag is false.
    pub progress: bool,
    pub on_change: Option<MirrorChangeCallback>,
    pub on_progress: Option<MirrorProgressCallback>,
}

impl Default for MirrorOptions {
    fn default() -> Self {
        Self {
            prefixes: vec!["/".to_string()],
            dry_run: false,
            prune: true,
            include_equals: false,
            batch: false,
            entries: None,
            ignore: Vec::new(),
            filter: None,
            metadata_equals: None,
            transformers: Vec::new(),
            dedup: false,
            preload: true,
            progress: false,
            on_change: None,
            on_progress: None,
        }
    }
}

/// Transfer statistics exposed by [`crate::HyperdriveMonitor`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TransferStats {
    /// Unix timestamp in milliseconds when monitoring started.
    pub start_time_ms: u64,
    /// Percentage of the configured target blocks observed since monitor start.
    pub percentage: f64,
    /// Currently attached content peers.
    pub peers: usize,
    /// Recent transfer rate in bytes per second.
    pub speed: f64,
    /// Payload-bearing blocks observed since monitor start.
    pub blocks: u64,
    /// Bytes observed since monitor start. Kept separately from
    /// `monitoring_bytes` for API parity with JavaScript Hyperdrive.
    pub total_bytes: u64,
    /// Bytes observed since monitor start.
    pub monitoring_bytes: u64,
    /// Target logical bytes for an entry-specific monitor, otherwise zero.
    pub target_bytes: u64,
    /// Target Hyperblobs blocks for an entry-specific monitor, otherwise zero.
    pub target_blocks: u64,
}

/// Point-in-time transfer monitor snapshot.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HyperdriveMonitorSnapshot {
    pub peers: usize,
    pub upload: TransferStats,
    pub download: TransferStats,
}
