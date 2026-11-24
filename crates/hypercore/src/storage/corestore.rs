//! Native HypercoreStorage/Corestore RocksDB backend.
//!
//! HypercoreStorage's `corestore` column family is the durable authority.
//! The current core engine still consumes byte-oriented `StoreInfo` codecs, so
//! this module exposes transient byte views where necessary, but those views do
//! not define Corestore session, transaction, migration, or snapshot semantics.
//! Blocks and Merkle nodes remain keyed records and are fetched lazily.

use async_trait::async_trait;
use blake2::{
    Blake2b, Blake2bMac, Digest,
    digest::{KeyInit, Mac, consts::U32},
};

type Blake2b256 = Blake2b<U32>;
use compact_encoding::CompactEncoding;
use futures::future::Either;
use rocksdb::{
    BlockBasedOptions, ColumnFamilyDescriptor, DB, DBCompressionType, Direction, IteratorMode,
    Options, WriteBatch as RocksWriteBatch, WriteOptions,
};
use std::{
    collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap},
    fmt,
    fs::{File, OpenOptions},
    io::{BufReader, Read, Seek, SeekFrom, Write},
    ops::Deref,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex as StdMutex, MutexGuard, OnceLock, RwLock as StdRwLock,
        RwLockReadGuard, Weak,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    HypercoreError, PartialKeypair,
    bitfield::BitfieldPageProvider,
    common::{Store, StoreInfo, StoreInfoInstruction, StoreInfoType},
    crypto::{Manifest, discovery_key},
    oplog::{
        Header, HeaderHints, HeaderTree, MAX_EXTERNAL_HEADER_BYTES, MAX_OPLOG_ENTRIES_BYTE_SIZE,
        Oplog,
    },
};
use hypercore_schema::{Hash, Node};

use super::{CorestoreStaticifySource, CorestoreUserDataVisitor, Storage, map_random_access_err};
use random_access_storage::{RandomAccess, RandomAccessError};

const COLUMN_FAMILY: &str = "corestore";
const SCHEMA_VERSION: u64 = 2;
const CORE_VERSION: u64 = 2;
const TREE_NODE_SIZE: u64 = 40;
// Per-runtime tree state holds authenticated roots and staged mutations. It is not
// the store-wide HypercoreStorage tree cache; old committed frontier nodes are pruned.
const CORESTORE_TREE_VIEW_MAX_ENTRIES: usize = 4096;
const DEFAULT_CORESTORE_TREE_CACHE_MAX_SIZE: usize = 8192;
const BITFIELD_PAGE_BYTES: u64 = 4096;
const JS_MAX_SAFE_UINT: u64 = 9_007_199_254_740_991;
const LEGACY_OPLOG_MAX_BYTES: u64 = 8_192 + MAX_OPLOG_ENTRIES_BYTE_SIZE;
const MAX_DEVICE_FILE_BYTES: u64 = 1024 * 1024;
const SNAPSHOT_COMMAND_QUEUE: usize = 64;
const SNAPSHOT_PREFIX_PAGE_ROWS: usize = 256;

type CorestoreRows = Vec<(Box<[u8]>, Box<[u8]>)>;
type CorestoreKeyValueVisitor<'a> = dyn FnMut(&[u8], &[u8]) -> Result<(), HypercoreError> + 'a;
type SnapshotRows = Vec<(Vec<u8>, Vec<u8>)>;
type SnapshotRowsReply = mpsc::SyncSender<Result<SnapshotRows, String>>;
type CorestoreUserDataMap = Arc<HashMap<String, Arc<[u8]>>>;

const TL_HEAD: u64 = 0;
const TL_CORE_BY_DKEY: u64 = 1;
const TL_CORE_BY_ALIAS: u64 = 2;
const TL_CORE: u64 = 3;
const TL_DATA: u64 = 4;
const TL_GROUP_BY_TOPIC: u64 = 5;
const TL_GROUP: u64 = 6;

const CORE_AUTH: u64 = 0;
const CORE_SESSIONS: u64 = 1;
const CORE_GROUP: u64 = 2;

const DATA_HEAD: u64 = 0;
const DATA_DEPENDENCY: u64 = 1;
const DATA_HINTS: u64 = 2;
const DATA_BLOCK: u64 = 3;
const DATA_TREE: u64 = 4;
const DATA_BITFIELD: u64 = 5;
const DATA_USER_DATA: u64 = 6;
const DATA_LOCAL: u64 = 7;
const DATA_MARK: u64 = 8;

fn lock_unpoison<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// RocksDB settings used by the native Corestore backend.
#[derive(Debug, Clone)]
pub struct CorestoreConfig {
    /// Request an fsync-backed RocksDB write for every Hypercore storage flush.
    /// RocksDB WAL durability is still enabled when this is false.
    pub sync: bool,
    /// Integrated BlobDB file size. HypercoreStorage defaults to 256 MiB.
    pub blob_file_size: u64,
    /// Optional Corestore DeviceFile id. Existing non-empty ids must match.
    pub id: Option<String>,
    /// Wait for the `CORESTORE` DeviceFile lock instead of failing fast.
    pub wait: bool,
    /// Open the physical RocksDB database read-only.
    pub read_only: bool,
    /// Skip DeviceFile validation/locking for an explicitly backup-safe open.
    pub allow_backup: bool,
    /// Create a recovery marker for any RocksDB open error, not only backwards
    /// sequence-number errors.
    pub always_recover: bool,
    /// Store-wide Merkle-node Xache generation threshold. Pinned HypercoreStorage defaults to 8192.
    pub tree_cache_max_size: usize,
    /// Store-wide Merkle-node Xache `maxAge` in milliseconds. Zero disables
    /// Xache's timed two-generation rotation.
    pub tree_cache_max_age_ms: u64,
}

/// Authentication metadata stored by HypercoreStorage for one core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorestoreAuth {
    /// Public Hypercore key.
    pub key: [u8; 32],
    /// Discovery key derived from `key`.
    pub discovery_key: [u8; 32],
    /// Optional manifest governing signature verification.
    pub manifest: Option<Manifest>,
    /// Persisted public or secret signing key pair.
    pub key_pair: Option<PartialKeypair>,
    /// Optional persisted block-encryption key.
    pub encryption_key: Option<Vec<u8>>,
}

/// Persisted Hypercore head metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorestoreHead {
    /// Current fork identifier.
    pub fork: u64,
    /// Authenticated block length.
    pub length: u64,
    /// Aggregate Merkle root hash.
    pub root_hash: [u8; 32],
    /// Optional authenticated head signature.
    pub signature: Option<Vec<u8>>,
    /// Storage group timestamp for this head.
    pub timestamp: u64,
}

/// Persisted Hypercore hints metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CorestoreHints {
    /// Largest locally contiguous block prefix.
    pub contiguous_length: u64,
    /// Persisted remote contiguous-length hint.
    pub remote_contiguous_length: u64,
    /// Non-zero while recovery is active.
    pub recovering: u64,
}

/// Store-level information for one discovery key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorestoreInfo {
    /// Discovery key used to locate the core.
    pub discovery_key: [u8; 32],
    /// Persisted core-record schema version.
    pub version: u64,
    /// Store-wide core namespace pointer.
    pub core_pointer: u64,
    /// Current logical data namespace pointer.
    pub data_pointer: u64,
    /// Authentication metadata, when initialized.
    pub auth: Option<CorestoreAuth>,
    /// Authenticated head, when non-empty.
    pub head: Option<CorestoreHead>,
    /// Persisted performance and recovery hints.
    pub hints: Option<CorestoreHints>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CorestoreDataAuditOptions {
    pub tree: bool,
    pub blocks: bool,
    pub bitfield: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CorestoreDataAuditStats {
    pub tree_nodes: u64,
    pub blocks: u64,
    pub bits: u64,
    pub dropped_tree_nodes: u64,
    pub dropped_blocks: u64,
    pub dropped_bits: u64,
    pub corrupt: bool,
    /// Half-open flat-tree ranges physically removed by destructive tree repair.
    /// These are retained only long enough to invalidate live Rust tree caches.
    pub(crate) dropped_tree_ranges: Vec<(u64, u64)>,
}

impl Default for CorestoreConfig {
    fn default() -> Self {
        Self {
            sync: false,
            blob_file_size: 256 * 1024 * 1024,
            id: None,
            wait: false,
            read_only: false,
            allow_backup: false,
            always_recover: false,
            tree_cache_max_size: DEFAULT_CORESTORE_TREE_CACHE_MAX_SIZE,
            tree_cache_max_age_ms: 0,
        }
    }
}

/// Shared handle to one Corestore database.
///
/// Reusing this handle avoids attempting to acquire RocksDB's process lock more
/// than once and is the preferred way to open multiple cores from one store.
#[derive(Clone)]
pub struct CorestoreHandle {
    inner: Arc<CorestoreDb>,
}

impl fmt::Debug for CorestoreHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CorestoreHandle")
            .field("path", &self.inner.root)
            .finish()
    }
}

/// Bounded cursor over Corestore discovery-key records.
///
/// Each `next()` seeks from the last returned key, so iteration does not retain
/// the full store index in memory.
#[derive(Debug, Clone)]
pub struct DiscoveryKeyCursor {
    db: Arc<CorestoreDb>,
    prefix: Vec<u8>,
    after: Option<Vec<u8>>,
    done: bool,
}

impl DiscoveryKeyCursor {
    /// Return the next discovery key in Corestore key order.
    pub fn next(&mut self) -> Result<Option<[u8; 32]>, HypercoreError> {
        if self.done {
            return Ok(None);
        }
        let _io = self.db.enter_io()?;
        let db = self.db.access()?;
        let cf = db.cf()?;
        let start = self.after.as_deref().unwrap_or(&self.prefix);
        for row in db.iterator_cf(cf, IteratorMode::From(start, Direction::Forward)) {
            let (key, _) = row.map_err(rocks_error)?;
            if !key.starts_with(&self.prefix) {
                self.done = true;
                return Ok(None);
            }
            if self
                .after
                .as_deref()
                .is_some_and(|after| key.as_ref() <= after)
            {
                continue;
            }
            let tail = key
                .get(self.prefix.len()..)
                .ok_or_else(|| corrupt_key("short discovery-key index"))?;
            let discovery_key = tail
                .try_into()
                .map_err(|_| corrupt_key("discovery-key index is not 32 bytes"))?;
            self.after = Some(key.into_vec());
            return Ok(Some(discovery_key));
        }
        self.done = true;
        Ok(None)
    }
}

/// Bounded cursor over aliases in one Corestore namespace.
#[derive(Debug, Clone)]
pub struct AliasCursor {
    db: Arc<CorestoreDb>,
    prefix: Vec<u8>,
    after: Option<Vec<u8>>,
    done: bool,
}

impl AliasCursor {
    /// Return the next `(name, discovery_key)` pair in Corestore key order.
    pub fn next(&mut self) -> Result<Option<(String, [u8; 32])>, HypercoreError> {
        if self.done {
            return Ok(None);
        }
        let _io = self.db.enter_io()?;
        let db = self.db.access()?;
        let cf = db.cf()?;
        let start = self.after.as_deref().unwrap_or(&self.prefix);
        for row in db.iterator_cf(cf, IteratorMode::From(start, Direction::Forward)) {
            let (key, value) = row.map_err(rocks_error)?;
            if !key.starts_with(&self.prefix) {
                self.done = true;
                return Ok(None);
            }
            if self
                .after
                .as_deref()
                .is_some_and(|after| key.as_ref() <= after)
            {
                continue;
            }
            let name = decode_index_string_tail(&key, self.prefix.len())?;
            let discovery_key = value
                .as_ref()
                .try_into()
                .map_err(|_| corrupt_value("alias discovery key is not 32 bytes"))?;
            self.after = Some(key.into_vec());
            return Ok(Some((name, discovery_key)));
        }
        self.done = true;
        Ok(None)
    }
}

impl CorestoreHandle {
    /// Open or create a HypercoreStorage/Corestore directory.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, HypercoreError> {
        Self::open_with_config(path, CorestoreConfig::default())
    }

    /// Open with explicit RocksDB durability/storage settings.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "public options constructors intentionally accept owned config values"
    )]
    pub fn open_with_config(
        path: impl AsRef<Path>,
        config: CorestoreConfig,
    ) -> Result<Self, HypercoreError> {
        let root = absolute_path(path.as_ref())?;
        if config.read_only {
            if !root.exists() {
                return Err(HypercoreError::InvalidOperation {
                    context: "Read-only Corestore storage does not exist".into(),
                });
            }
        } else {
            std::fs::create_dir_all(&root)?;
        }
        let registry_key = CorestoreDbRegistryKey {
            root: root.clone(),
            read_only: config.read_only,
        };
        let registry = DB_REGISTRY.get_or_init(|| StdMutex::new(HashMap::new()));
        let mut registry = lock_unpoison(registry);
        registry.retain(|_, weak| weak.strong_count() != 0);
        let concurrent_primary = config.read_only
            && registry
                .get(&CorestoreDbRegistryKey {
                    root: root.clone(),
                    read_only: false,
                })
                .and_then(Weak::upgrade)
                .is_some_and(|db| !db.is_closed());
        if !config.read_only
            && registry
                .get(&CorestoreDbRegistryKey {
                    root: root.clone(),
                    read_only: true,
                })
                .and_then(Weak::upgrade)
                .is_some_and(|db| !db.is_closed() && db.secondary_path.is_none())
        {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot safely open writable Corestore while a standalone RocksDB read-only allocation is active".into(),
            });
        }
        if let Some(existing) = registry.get(&registry_key).and_then(Weak::upgrade) {
            if existing.is_closed() {
                // `is_closed` includes the Closing phase. Wait until the old native
                // DB and DeviceFile are actually released before reopening this exact
                // physical mode; otherwise a concurrent reopen could race its locks.
                existing.wait_closed();
                registry.remove(&registry_key);
            } else {
                if existing.sync != config.sync
                    || existing.blob_file_size != config.blob_file_size
                    || existing.id != config.id
                    || existing.read_only != config.read_only
                    || existing.allow_backup != config.allow_backup
                    || existing.tree_cache.max_size() != config.tree_cache_max_size
                    || existing.tree_cache.max_age_ms() != config.tree_cache_max_age_ms
                {
                    return Err(HypercoreError::InvalidOperation {
                        context: "Corestore path is already open with different RocksDB settings"
                            .into(),
                    });
                }
                return Ok(Self { inner: existing });
            }
        }
        // Pinned Corestore 7.12.3 permits a physical read-only root alongside an
        // already-open writable root for the same directory. Keep those allocations
        // distinct. Standard RocksDB documents Open + OpenForReadOnly as undefined,
        // so that concurrent case uses a supported secondary instance instead.
        let db = Arc::new(CorestoreDb::open(
            root.clone(),
            &config,
            concurrent_primary,
        )?);
        registry.insert(registry_key, Arc::downgrade(&db));
        Ok(Self { inner: db })
    }

    /// Filesystem root containing the `db` directory used by HypercoreStorage.
    pub fn path(&self) -> &Path {
        &self.inner.root
    }

    /// Suspend physical Corestore database I/O until [`CorestoreHandle::resume`] is called.
    ///
    /// Suspension drains in-flight Rust Corestore operations, pauses RocksDB background work,
    /// and releases the Corestore DeviceFile lock. New reads and writes block at the shared
    /// database gate until resume completes.
    pub fn suspend(&self) -> Result<(), HypercoreError> {
        self.inner.suspend()
    }

    /// Resume a database suspended with [`CorestoreHandle::suspend`].
    pub fn resume(&self) -> Result<(), HypercoreError> {
        self.inner.resume()
    }

    /// Whether this shared physical Corestore is suspended or changing suspension state.
    pub fn is_suspended(&self) -> bool {
        self.inner.is_suspended()
    }

    /// Explicitly close the shared physical RocksDB and DeviceFile resources.
    ///
    /// Existing clones remain valid Rust values but all subsequent I/O through
    /// them fails. A new [`CorestoreHandle::open`] for the same path creates a
    /// fresh physical database even while stale clones are still alive.
    pub fn close(&self) -> Result<(), HypercoreError> {
        self.inner.close()
    }

    /// Whether this physical Corestore allocation has begun or completed close.
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// Discovery key marked as the Corestore default core, if one exists.
    pub fn default_discovery_key(&self) -> Result<Option<[u8; 32]>, HypercoreError> {
        Ok(self
            .inner
            .read_store_head()?
            .and_then(|head| head.default_discovery_key))
    }

    /// Corestore seed, if present.
    pub fn seed(&self) -> Result<Option<[u8; 32]>, HypercoreError> {
        Ok(self.inner.read_store_head()?.and_then(|head| head.seed))
    }

    /// Set the Corestore seed. If `overwrite` is false an existing seed wins.
    pub fn set_seed(&self, seed: [u8; 32], overwrite: bool) -> Result<[u8; 32], HypercoreError> {
        let _guard = self
            .inner
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut head = self.inner.read_store_head()?.unwrap_or(StoreHead {
            version: SCHEMA_VERSION,
            ..StoreHead::default()
        });
        if head.seed.is_none() || overwrite {
            head.seed = Some(seed);
        }
        let result = head.seed.ok_or_else(|| HypercoreError::InvalidOperation {
            context: "Corestore seed update produced no seed".into(),
        })?;
        let mut batch = CorestoreBatch::default();
        batch.put_cf(self.inner.cf()?, key_store_head(), encode_store_head(&head));
        self.inner.write(&batch)?;
        Ok(result)
    }

    /// Set the default discovery key. If `overwrite` is false an existing key wins.
    pub fn set_default_discovery_key(
        &self,
        discovery_key: [u8; 32],
        overwrite: bool,
    ) -> Result<[u8; 32], HypercoreError> {
        let _guard = self
            .inner
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut head = self.inner.read_store_head()?.unwrap_or(StoreHead {
            version: SCHEMA_VERSION,
            ..StoreHead::default()
        });
        if head.default_discovery_key.is_none() || overwrite {
            head.default_discovery_key = Some(discovery_key);
        }
        let result =
            head.default_discovery_key
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "Corestore default discovery key update produced no key".into(),
                })?;
        let mut batch = CorestoreBatch::default();
        batch.put_cf(self.inner.cf()?, key_store_head(), encode_store_head(&head));
        self.inner.write(&batch)?;
        Ok(result)
    }

    /// Test whether a discovery-key record exists.
    pub fn has_core(
        &self,
        discovery_key: [u8; 32],
        if_migrated: bool,
    ) -> Result<bool, HypercoreError> {
        let Some(record) = read_core_record(self.inner.as_ref(), &discovery_key)? else {
            return Ok(false);
        };
        Ok(!if_migrated || record.version != 0)
    }

    #[cfg(test)]
    pub(crate) fn test_allocation_identity(&self) -> usize {
        Arc::as_ptr(&self.inner) as usize
    }

    #[cfg(test)]
    pub(crate) fn test_secondary_path(&self) -> Option<PathBuf> {
        self.inner.secondary_path.clone()
    }

    #[cfg(test)]
    pub(crate) fn test_tree_cache_max_size(&self) -> usize {
        self.inner.tree_cache.max_size()
    }

    #[cfg(test)]
    pub(crate) fn test_tree_cache_max_age_ms(&self) -> u64 {
        self.inner.tree_cache.max_age_ms()
    }

    #[cfg(test)]
    pub(crate) fn test_tree_cache_len(&self) -> usize {
        self.inner.tree_cache.len()
    }

    #[cfg(test)]
    pub(crate) fn test_read_tree_node_into_shared_cache(
        &self,
        discovery_key: [u8; 32],
        index: u64,
    ) -> Result<bool, HypercoreError> {
        let binding = lookup_core(self.inner.as_ref(), discovery_key)?.ok_or_else(|| {
            HypercoreError::InvalidOperation {
                context: format!(
                    "Corestore has no core for discovery key {}",
                    hex_key(&discovery_key)
                ),
            }
        })?;
        let view = CorestoreTreeView::new(Some(self.inner.tree_cache.clone()));
        Ok(effective_tree_meta(
            self.inner.as_ref(),
            binding.data_pointer,
            &binding.dependencies,
            &view,
            index,
        )?
        .is_some())
    }

    #[cfg(test)]
    pub(crate) fn test_delete_block(
        &self,
        discovery_key: [u8; 32],
        index: u64,
    ) -> Result<(), HypercoreError> {
        let binding = lookup_core(self.inner.as_ref(), discovery_key)?.ok_or_else(|| {
            HypercoreError::InvalidOperation {
                context: format!(
                    "Corestore has no core for discovery key {}",
                    hex_key(&discovery_key)
                ),
            }
        })?;
        let _guard = lock_unpoison(&self.inner.write_lock);
        let mut batch = CorestoreBatch::default();
        batch.delete_cf(self.inner.cf()?, key_block(binding.data_pointer, index));
        self.inner.write(&batch)
    }

    #[cfg(test)]
    pub(crate) fn test_delete_tree_node(
        &self,
        discovery_key: [u8; 32],
        index: u64,
    ) -> Result<(), HypercoreError> {
        let binding = lookup_core(self.inner.as_ref(), discovery_key)?.ok_or_else(|| {
            HypercoreError::InvalidOperation {
                context: format!(
                    "Corestore has no core for discovery key {}",
                    hex_key(&discovery_key)
                ),
            }
        })?;
        let _guard = lock_unpoison(&self.inner.write_lock);
        let mut batch = CorestoreBatch::default();
        batch.delete_cf(self.inner.cf()?, key_tree(binding.data_pointer, index));
        self.inner.write(&batch)
    }

    /// Read a core's authentication record without opening the core.
    pub fn get_auth(
        &self,
        discovery_key: [u8; 32],
    ) -> Result<Option<CorestoreAuth>, HypercoreError> {
        let Some(record) = read_core_record(self.inner.as_ref(), &discovery_key)? else {
            return Ok(None);
        };
        self.inner
            .get(&key_auth(record.core_pointer))?
            .map(|raw| decode_auth(&raw).map(CorestoreAuth::from))
            .transpose()
    }

    /// Read the store metadata for one core without opening it.
    pub fn get_info(
        &self,
        discovery_key: [u8; 32],
    ) -> Result<Option<CorestoreInfo>, HypercoreError> {
        let Some(record) = read_core_record(self.inner.as_ref(), &discovery_key)? else {
            return Ok(None);
        };
        let auth = self
            .inner
            .get(&key_auth(record.core_pointer))?
            .map(|raw| decode_auth(&raw).map(CorestoreAuth::from))
            .transpose()?;
        let head = self
            .inner
            .get(&key_head(record.data_pointer))?
            .map(|raw| decode_head(&raw).map(CorestoreHead::from))
            .transpose()?;
        let hints = self
            .inner
            .get(&key_hints(record.data_pointer))?
            .map(|raw| decode_hints(&raw).map(CorestoreHints::from))
            .transpose()?;
        Ok(Some(CorestoreInfo {
            discovery_key,
            version: record.version,
            core_pointer: record.core_pointer,
            data_pointer: record.data_pointer,
            auth,
            head,
            hints,
        }))
    }

    /// Create a bounded cursor over discovery keys in Corestore key order.
    pub fn discovery_key_cursor(&self) -> DiscoveryKeyCursor {
        DiscoveryKeyCursor {
            db: self.inner.clone(),
            prefix: key_parts(&[TL_CORE_BY_DKEY]),
            after: None,
            done: false,
        }
    }

    /// Enumerate all discovery keys in Corestore key order.
    /// Prefer [`CorestoreHandle::discovery_key_cursor`] for large stores.
    pub fn discovery_keys(&self) -> Result<Vec<[u8; 32]>, HypercoreError> {
        let mut cursor = self.discovery_key_cursor();
        let mut keys = Vec::new();
        while let Some(key) = cursor.next()? {
            keys.push(key);
        }
        Ok(keys)
    }

    /// Resolve one `{namespace, name}` alias.
    pub fn get_alias(
        &self,
        namespace: [u8; 32],
        name: &str,
    ) -> Result<Option<[u8; 32]>, HypercoreError> {
        let alias = CoreAlias {
            name: name.to_owned(),
            namespace,
        };
        self.inner
            .get(&key_core_by_alias(&alias))?
            .map(|raw| {
                raw.as_slice()
                    .try_into()
                    .map_err(|_| corrupt_value("alias discovery key is not 32 bytes"))
            })
            .transpose()
    }

    /// Create a bounded cursor over aliases in one namespace.
    pub fn alias_cursor(&self, namespace: [u8; 32]) -> AliasCursor {
        AliasCursor {
            db: self.inner.clone(),
            prefix: key_core_by_alias_prefix(&namespace),
            after: None,
            done: false,
        }
    }

    /// Enumerate aliases in one namespace.
    /// Prefer [`CorestoreHandle::alias_cursor`] for large stores.
    pub fn aliases(&self, namespace: [u8; 32]) -> Result<Vec<(String, [u8; 32])>, HypercoreError> {
        let mut cursor = self.alias_cursor(namespace);
        let mut aliases = Vec::new();
        while let Some(alias) = cursor.next()? {
            aliases.push(alias);
        }
        Ok(aliases)
    }

    /// Return the persistent Corestore primary key, creating it on first use.
    ///
    /// This mirrors Corestore JS's `_getOrSetSeed`: all deterministic named-core
    /// keypairs derive from this one 32-byte store secret.
    pub fn primary_key(&self) -> Result<[u8; 32], HypercoreError> {
        if let Some(seed) = self.seed()? {
            return Ok(seed);
        }
        self.set_seed(rand::random(), false)
    }

    /// Derive the Ed25519 keypair used by Corestore JS for `{ namespace, name }`.
    pub fn create_key_pair(
        &self,
        namespace: [u8; 32],
        name: impl AsRef<[u8]>,
    ) -> Result<PartialKeypair, HypercoreError> {
        Self::create_key_pair_from_primary(self.primary_key()?, namespace, name)
    }

    /// Derive a Corestore keypair from an already-loaded primary key without storage I/O.
    ///
    /// Corestore JS retains `primaryKey` after ReadyResource close, so the high-level
    /// compatibility wrapper uses this path for post-close `createKeyPair()`.
    pub(crate) fn create_key_pair_from_primary(
        primary_key: [u8; 32],
        namespace: [u8; 32],
        name: impl AsRef<[u8]>,
    ) -> Result<PartialKeypair, HypercoreError> {
        let seed = corestore_seed(&primary_key, &namespace, name.as_ref())?;
        let secret = ed25519_dalek::SigningKey::from_bytes(&seed);
        Ok(PartialKeypair {
            public: secret.verifying_key(),
            secret: Some(secret),
        })
    }

    /// Persist a Corestore `{ namespace, name }` alias for an existing core.
    ///
    /// If `overwrite` is false, an existing alias wins and its discovery key is
    /// returned. On success both the alias index and the core record's embedded
    /// alias match HypercoreStorage's durable representation.
    pub fn set_alias(
        &self,
        namespace: [u8; 32],
        name: impl Into<String>,
        discovery_key: [u8; 32],
        overwrite: bool,
    ) -> Result<[u8; 32], HypercoreError> {
        let alias = CoreAlias {
            name: name.into(),
            namespace,
        };
        let _guard = lock_unpoison(&self.inner.write_lock);
        let Some(mut record) = read_core_record(self.inner.as_ref(), &discovery_key)? else {
            return Err(HypercoreError::InvalidOperation {
                context: format!(
                    "Cannot alias missing Corestore core {}",
                    hex_key(&discovery_key)
                ),
            });
        };
        let cf = self.inner.cf()?;
        let mut batch = CorestoreBatch::default();
        if let Some(existing) = self.inner.get(&key_core_by_alias(&alias))? {
            let existing: [u8; 32] = existing
                .as_slice()
                .try_into()
                .map_err(|_| corrupt_value("alias discovery key is not 32 bytes"))?;
            if !overwrite && existing != discovery_key {
                return Ok(existing);
            }
            if existing == discovery_key && record.alias.as_ref() == Some(&alias) {
                return Ok(existing);
            }
            if existing != discovery_key
                && let Some(mut old_record) = read_core_record(self.inner.as_ref(), &existing)?
                && old_record.alias.as_ref() == Some(&alias)
            {
                old_record.alias = None;
                batch.put_cf(
                    cf,
                    key_core_by_dkey(&existing),
                    encode_core_record(&old_record),
                );
            }
        }
        record.alias = Some(alias.clone());
        batch.put_cf(cf, key_core_by_alias(&alias), discovery_key);
        batch.put_cf(
            cf,
            key_core_by_dkey(&discovery_key),
            encode_core_record(&record),
        );
        self.inner.write(&batch)?;
        Ok(discovery_key)
    }

    /// Enumerate discovery keys belonging to one Corestore namespace.
    pub fn list_namespace(&self, namespace: [u8; 32]) -> Result<Vec<[u8; 32]>, HypercoreError> {
        let mut cursor = self.alias_cursor(namespace);
        let mut keys = Vec::new();
        while let Some((_, key)) = cursor.next()? {
            keys.push(key);
        }
        Ok(keys)
    }

    /// Enumerate the latest durable member updates for one Corestore group.
    ///
    /// HypercoreStorage stores at most one current update row per core in a group,
    /// keyed by `(group pointer, head timestamp, core pointer)`. Pinned
    /// `createGroupUpdateStream()` scans those rows newest-first by default and
    /// supports an inclusive timestamp lower bound.
    pub fn group_updates(
        &self,
        topic: [u8; 32],
        since: u64,
        reverse: bool,
    ) -> Result<Vec<[u8; 32]>, HypercoreError> {
        let Some(raw) = self.inner.get(&key_group_by_topic(&topic))? else {
            return Ok(Vec::new());
        };
        let mut reader = CompactReader::new(&raw);
        let group = persisted_index_pointer(reader.uint()?, "group topic pointer")?;
        reader.finish()?;

        let prefix = key_parts(&[TL_GROUP, group]);
        let mut updates = Vec::new();
        self.inner.for_each_prefix(&prefix, &mut |key, value| {
            let timestamp_end = prefix
                .len()
                .checked_add(8)
                .ok_or_else(|| overflow("group update timestamp offset"))?;
            let timestamp_bytes = key
                .get(prefix.len()..timestamp_end)
                .ok_or_else(|| corrupt_key("group update key is missing its timestamp"))?;
            let timestamp = u64::from_be_bytes(
                timestamp_bytes
                    .try_into()
                    .map_err(|_| corrupt_key("group update timestamp is not 8 bytes"))?,
            );
            if timestamp < since {
                return Ok(());
            }
            let member: [u8; 32] = value
                .try_into()
                .map_err(|_| corrupt_value("group update member key is not 32 bytes"))?;
            updates.push(member);
            Ok(())
        })?;
        if reverse {
            updates.reverse();
        }
        Ok(updates)
    }

    /// Mark every stored core as recovering with one shared timestamp.
    pub fn set_recovering(&self) -> Result<u64, HypercoreError> {
        let recovering = now_millis();
        let mut cursor = self.discovery_key_cursor();
        let _guard = self
            .inner
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cf = self.inner.cf()?;
        let mut batch = CorestoreBatch::default();
        let mut pending = 0usize;
        while let Some(discovery_key) = cursor.next()? {
            let Some(record) = read_core_record(self.inner.as_ref(), &discovery_key)? else {
                continue;
            };
            let mut hints = self
                .inner
                .get(&key_hints(record.data_pointer))?
                .map(|raw| decode_hints(&raw))
                .transpose()?
                .unwrap_or_default();
            hints.recovering = recovering;
            batch.put_cf(cf, key_hints(record.data_pointer), encode_hints(&hints));
            pending += 1;
            if pending >= 16 * 1024 {
                self.inner.write(&batch)?;
                batch = CorestoreBatch::default();
                pending = 0;
            }
        }
        if pending != 0 {
            self.inner.write(&batch)?;
        }
        Ok(recovering)
    }

    /// Audit one stored default core using Hypercore 11.35.4's tree/block/bitfield rules.
    ///
    /// This deliberately operates on the default data namespace only, which is the surface
    /// Corestore 7.12.3 exposes through `store.audit()`. Named Hypercore sessions are not
    /// enumerated by the JavaScript audit helper either.
    pub(crate) fn audit_core_data(
        &self,
        discovery_key: [u8; 32],
        options: CorestoreDataAuditOptions,
    ) -> Result<Option<CorestoreDataAuditStats>, HypercoreError> {
        let Some(record) = read_core_record(self.inner.as_ref(), &discovery_key)? else {
            return Err(HypercoreError::InvalidOperation {
                context: format!(
                    "Corestore has no core for discovery key {}",
                    hex_key(&discovery_key)
                ),
            });
        };
        if record.version < 1 {
            return Ok(None);
        }
        let binding = lookup_core(self.inner.as_ref(), discovery_key)?.ok_or_else(|| {
            HypercoreError::InvalidOperation {
                context: format!(
                    "Corestore has no core for discovery key {}",
                    hex_key(&discovery_key)
                ),
            }
        })?;
        let head = read_head(self.inner.as_ref(), &binding)?.unwrap_or_default();
        let data_pointer = binding.data_pointer;
        let mut stats = CorestoreDataAuditStats::default();

        if options.tree {
            let mut roots = Vec::new();
            flat_tree::full_roots(
                head.length
                    .checked_mul(2)
                    .ok_or_else(|| overflow("audit tree length"))?,
                &mut roots,
            );
            stats.tree_nodes = roots.len() as u64;
            let mut stack = Vec::with_capacity(roots.len());
            for index in roots {
                match audit_tree_meta(self.inner.as_ref(), data_pointer, index)? {
                    Some(node) => stack.push((index, node)),
                    None if options.dry_run => stats.corrupt = true,
                    None => {
                        self.delete_core(discovery_key)?;
                        return Ok(None);
                    }
                }
            }

            let mut batch = CorestoreBatch::default();
            while let Some((index, parent)) = stack.pop() {
                if index & 1 == 0 {
                    continue;
                }
                let mut left = flat_tree::Iterator::new(index);
                let left_index = left.left_child();
                let mut right = flat_tree::Iterator::new(index);
                let right_index = right.right_child();
                let left = audit_tree_meta(self.inner.as_ref(), data_pointer, left_index)?;
                let right = audit_tree_meta(self.inner.as_ref(), data_pointer, right_index)?;
                if audit_bad_tree(parent, left_index, left, right_index, right)? {
                    if !options.dry_run {
                        let left_span = flat_tree::left_span(index);
                        let right_span = flat_tree::right_span(index)
                            .checked_add(1)
                            .ok_or_else(|| overflow("audit tree range"))?;
                        batch.delete_range_cf(
                            self.inner.cf()?,
                            key_tree(data_pointer, left_span),
                            key_tree(data_pointer, right_span),
                        );
                        stats.dropped_tree_ranges.push((left_span, right_span));
                    }
                    stats.dropped_tree_nodes = stats.dropped_tree_nodes.saturating_add(1);
                    continue;
                }
                if let (Some(left), Some(right)) = (left, right) {
                    stats.tree_nodes = stats.tree_nodes.saturating_add(2);
                    stack.push((left_index, left));
                    stack.push((right_index, right));
                }
            }
            if !options.dry_run && !batch.is_empty() {
                let _guard = lock_unpoison(&self.inner.write_lock);
                self.inner.write(&batch)?;
            }
        }

        if options.blocks {
            let pages = read_pages(self.inner.as_ref(), data_pointer, false)?
                .into_iter()
                .collect::<BTreeMap<_, _>>();
            let prefix = key_block_prefix(data_pointer);
            let mut stored = Vec::new();
            self.inner.for_each_prefix(&prefix, &mut |key, value| {
                stored.push((decode_index_uint_tail(key, prefix.len())?, value.to_vec()));
                Ok(())
            })?;
            let mut batch = CorestoreBatch::default();
            for (index, value) in stored {
                if !audit_bitfield_get(&pages, index) {
                    if !options.dry_run {
                        batch.delete_cf(self.inner.cf()?, key_block(data_pointer, index));
                    }
                    stats.dropped_blocks = stats.dropped_blocks.saturating_add(1);
                }
                let leaf_index = index
                    .checked_mul(2)
                    .ok_or_else(|| overflow("audit block tree index"))?;
                let tree = audit_tree_meta(self.inner.as_ref(), data_pointer, leaf_index)?;
                let hash = Hash::data(&value);
                let bad = tree.is_none_or(|node| {
                    node.size != value.len() as u64 || node.hash.as_slice() != hash.as_bytes()
                });
                if bad {
                    if !options.dry_run {
                        batch.delete_cf(self.inner.cf()?, key_block(data_pointer, index));
                    }
                    stats.dropped_blocks = stats.dropped_blocks.saturating_add(1);
                    continue;
                }
                stats.blocks = stats.blocks.saturating_add(1);
            }
            if !options.dry_run && !batch.is_empty() {
                let _guard = lock_unpoison(&self.inner.write_lock);
                self.inner.write(&batch)?;
            }
        }

        if options.bitfield {
            let mut pages = read_pages(self.inner.as_ref(), data_pointer, false)?
                .into_iter()
                .collect::<BTreeMap<_, _>>();
            let mut dirty = BTreeSet::new();
            let set_bits = audit_set_bits(&pages)?;
            for index in set_bits {
                if self.inner.get(&key_block(data_pointer, index))?.is_none() {
                    stats.dropped_bits = stats.dropped_bits.saturating_add(1);
                    if !options.dry_run {
                        audit_bitfield_set(&mut pages, index, false)?;
                        dirty.insert(index / (BITFIELD_PAGE_BYTES * 8));
                    }
                    continue;
                }
                stats.bits = stats.bits.saturating_add(1);
            }
            if !options.dry_run && !dirty.is_empty() {
                let cf = self.inner.cf()?;
                let mut batch = CorestoreBatch::default();
                for page_index in dirty {
                    match pages.get(&page_index) {
                        Some(page) if page.iter().any(|byte| *byte != 0) => {
                            batch.put_cf(cf, key_bitfield(data_pointer, page_index), page.clone());
                        }
                        _ => batch.delete_cf(cf, key_bitfield(data_pointer, page_index)),
                    }
                }
                let _guard = lock_unpoison(&self.inner.write_lock);
                self.inner.write(&batch)?;
            }
        }

        Ok(Some(stats))
    }

    /// Register a prologue-only static Hypercore that reuses an existing Corestore
    /// core/data pointer pair, matching HypercoreStorage `createCore({ core: ptrs })`.
    ///
    /// Pinned hypercore-storage deliberately reuses `ptrs.corePointer` as well as
    /// `ptrs.dataPointer`, so the new static auth replaces the auth stored at that
    /// shared core pointer. Do not allocate a fresh core pointer here.
    pub(crate) fn create_static_core(
        &self,
        core_pointer: u64,
        data_pointer: u64,
        manifest: Manifest,
    ) -> Result<[u8; 32], HypercoreError> {
        let key = manifest.key(false)?;
        let discovery_key = discovery_key(&key);
        let _guard = lock_unpoison(&self.inner.write_lock);
        if read_core_record(self.inner.as_ref(), &discovery_key)?.is_some() {
            return Ok(discovery_key);
        }

        let mut store_head = self.inner.read_store_head()?.unwrap_or_default();
        if store_head.default_discovery_key.is_none() {
            store_head.default_discovery_key = Some(discovery_key);
        }
        let mut batch = CorestoreBatch::default();
        let cf = self.inner.cf()?;
        batch.put_cf(cf, key_store_head(), encode_store_head(&store_head));
        batch.put_cf(
            cf,
            key_core_by_dkey(&discovery_key),
            encode_core_record(&CoreRecord {
                version: CORE_VERSION,
                core_pointer,
                data_pointer,
                alias: None,
            }),
        );
        batch.put_cf(
            cf,
            key_auth(core_pointer),
            encode_auth(&AuthRecord {
                key,
                discovery_key,
                manifest: Some(manifest),
                key_pair: None,
                encryption_key: None,
            })?,
        );
        self.inner.write(&batch)?;
        Ok(discovery_key)
    }

    /// Apply HypercoreStorage's manifest-v0 audit repair.
    pub fn audit(&self) -> Result<usize, HypercoreError> {
        let mut cursor = self.discovery_key_cursor();
        let _guard = self
            .inner
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cf = self.inner.cf()?;
        let mut repaired = 0;
        while let Some(discovery_key) = cursor.next()? {
            let Some(record) = read_core_record(self.inner.as_ref(), &discovery_key)? else {
                continue;
            };
            let Some(raw) = self.inner.get(&key_auth(record.core_pointer))? else {
                continue;
            };
            let mut auth = decode_auth(&raw)?;
            let Some(manifest) = auth.manifest.as_mut() else {
                continue;
            };
            if manifest.version > 0 || manifest.linked.is_none() {
                continue;
            }
            manifest.linked = None;
            let mut batch = CorestoreBatch::default();
            batch.put_cf(cf, key_auth(record.core_pointer), encode_auth(&auth)?);
            self.inner.write(&batch)?;
            repaired += 1;
        }
        Ok(repaired)
    }

    /// Delete a core with HypercoreStorage 3.2.1's observable semantics.
    pub fn delete_core(&self, discovery_key: [u8; 32]) -> Result<bool, HypercoreError> {
        let Some(record) = read_core_record(self.inner.as_ref(), &discovery_key)? else {
            return Ok(false);
        };
        if self.inner.get(&key_auth(record.core_pointer))?.is_none() {
            return Ok(false);
        }
        let sessions = self
            .inner
            .get(&key_core_sessions(record.core_pointer))?
            .map(|raw| decode_sessions(&raw))
            .transpose()?
            .unwrap_or_default();
        let _guard = self
            .inner
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cf = self.inner.cf()?;
        let mut batch = CorestoreBatch::default();
        batch.delete_cf(cf, key_core_by_dkey(&discovery_key));
        let core_end = record
            .core_pointer
            .checked_add(1)
            .ok_or_else(|| overflow("core pointer delete range"))?;
        batch.delete_range_cf(
            cf,
            key_parts(&[TL_CORE, record.core_pointer]),
            key_parts(&[TL_CORE, core_end]),
        );
        for session in sessions {
            let data_end = session
                .data_pointer
                .checked_add(1)
                .ok_or_else(|| overflow("data pointer delete range"))?;
            batch.delete_range_cf(
                cf,
                key_parts(&[TL_DATA, session.data_pointer]),
                key_parts(&[TL_DATA, data_end]),
            );
        }
        self.inner.write(&batch)?;
        Ok(true)
    }
}

/// Derive a child Corestore namespace exactly like `corestore.namespace(name)`.
pub fn derive_corestore_namespace(
    namespace: [u8; 32],
    name: impl AsRef<[u8]>,
) -> Result<[u8; 32], HypercoreError> {
    blake2b_256(&[&namespace, name.as_ref()])
}

fn corestore_seed(
    primary_key: &[u8; 32],
    namespace: &[u8; 32],
    name: &[u8],
) -> Result<[u8; 32], HypercoreError> {
    let ns = corestore_key_namespace()?;
    blake2b_256_keyed(primary_key, &[&ns, namespace, name])
}

fn corestore_key_namespace() -> Result<[u8; 32], HypercoreError> {
    let first = blake2b_256(&[b"corestore"])?;
    let mut namespaced = [0u8; 33];
    namespaced[..32].copy_from_slice(&first);
    // `hypercore-crypto.namespace('corestore', 1)` uses id 0.
    namespaced[32] = 0;
    blake2b_256(&[&namespaced])
}

fn blake2b_256(parts: &[&[u8]]) -> Result<[u8; 32], HypercoreError> {
    let mut hasher = Blake2b256::new();
    for part in parts {
        Digest::update(&mut hasher, part);
    }
    let bytes = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

fn blake2b_256_keyed(key: &[u8], parts: &[&[u8]]) -> Result<[u8; 32], HypercoreError> {
    type Blake2bMac256 = Blake2bMac<U32>;
    let mut mac = <Blake2bMac256 as KeyInit>::new_from_slice(key).map_err(|_| {
        HypercoreError::BadArgument {
            context: "Invalid Corestore Blake2b key length".into(),
        }
    })?;
    for part in parts {
        Mac::update(&mut mac, part);
    }
    let bytes = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CorestoreDbRegistryKey {
    root: PathBuf,
    read_only: bool,
}

static DB_REGISTRY: OnceLock<StdMutex<HashMap<CorestoreDbRegistryKey, Weak<CorestoreDb>>>> =
    OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CorestoreIoPhase {
    Active,
    Suspending,
    Suspended,
    Resuming,
    Closing,
    Closed,
}

#[derive(Debug)]
struct CorestoreIoState {
    phase: CorestoreIoPhase,
    active: usize,
}

#[derive(Debug)]
struct CorestoreIoGate {
    state: StdMutex<CorestoreIoState>,
    changed: Condvar,
}

impl CorestoreIoGate {
    fn new() -> Self {
        Self {
            state: StdMutex::new(CorestoreIoState {
                phase: CorestoreIoPhase::Active,
                active: 0,
            }),
            changed: Condvar::new(),
        }
    }

    fn wait<'a>(
        &self,
        guard: MutexGuard<'a, CorestoreIoState>,
    ) -> MutexGuard<'a, CorestoreIoState> {
        self.changed
            .wait(guard)
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn enter(&self) -> Result<CorestoreIoGuard<'_>, HypercoreError> {
        let mut state = lock_unpoison(&self.state);
        loop {
            match state.phase {
                CorestoreIoPhase::Active => {
                    state.active = state.active.saturating_add(1);
                    return Ok(CorestoreIoGuard { gate: self });
                }
                CorestoreIoPhase::Closing | CorestoreIoPhase::Closed => {
                    return Err(corestore_closed_error());
                }
                CorestoreIoPhase::Suspending
                | CorestoreIoPhase::Suspended
                | CorestoreIoPhase::Resuming => state = self.wait(state),
            }
        }
    }

    fn begin_suspend(&self) -> Result<bool, HypercoreError> {
        let mut state = lock_unpoison(&self.state);
        loop {
            match state.phase {
                CorestoreIoPhase::Active => {
                    state.phase = CorestoreIoPhase::Suspending;
                    while state.active != 0 {
                        state = self.wait(state);
                    }
                    return Ok(true);
                }
                CorestoreIoPhase::Suspended => return Ok(false),
                CorestoreIoPhase::Suspending | CorestoreIoPhase::Resuming => {
                    state = self.wait(state);
                }
                CorestoreIoPhase::Closing | CorestoreIoPhase::Closed => {
                    return Err(corestore_closed_error());
                }
            }
        }
    }

    fn finish_suspend(&self, success: bool) {
        let mut state = lock_unpoison(&self.state);
        debug_assert_eq!(state.phase, CorestoreIoPhase::Suspending);
        state.phase = if success {
            CorestoreIoPhase::Suspended
        } else {
            CorestoreIoPhase::Active
        };
        self.changed.notify_all();
    }

    fn begin_resume(&self) -> Result<bool, HypercoreError> {
        let mut state = lock_unpoison(&self.state);
        loop {
            match state.phase {
                CorestoreIoPhase::Suspended => {
                    state.phase = CorestoreIoPhase::Resuming;
                    return Ok(true);
                }
                CorestoreIoPhase::Active => return Ok(false),
                CorestoreIoPhase::Suspending | CorestoreIoPhase::Resuming => {
                    state = self.wait(state);
                }
                CorestoreIoPhase::Closing | CorestoreIoPhase::Closed => {
                    return Err(corestore_closed_error());
                }
            }
        }
    }

    fn finish_resume(&self, success: bool) {
        let mut state = lock_unpoison(&self.state);
        debug_assert_eq!(state.phase, CorestoreIoPhase::Resuming);
        state.phase = if success {
            CorestoreIoPhase::Active
        } else {
            CorestoreIoPhase::Suspended
        };
        self.changed.notify_all();
    }

    fn begin_close(&self) -> bool {
        let mut state = lock_unpoison(&self.state);
        loop {
            match state.phase {
                CorestoreIoPhase::Active | CorestoreIoPhase::Suspended => {
                    state.phase = CorestoreIoPhase::Closing;
                    while state.active != 0 {
                        state = self.wait(state);
                    }
                    return true;
                }
                CorestoreIoPhase::Closing => state = self.wait(state),
                CorestoreIoPhase::Closed => return false,
                CorestoreIoPhase::Suspending | CorestoreIoPhase::Resuming => {
                    state = self.wait(state);
                }
            }
        }
    }

    fn finish_close(&self) {
        let mut state = lock_unpoison(&self.state);
        debug_assert_eq!(state.phase, CorestoreIoPhase::Closing);
        debug_assert_eq!(state.active, 0);
        state.phase = CorestoreIoPhase::Closed;
        self.changed.notify_all();
    }

    fn is_closed(&self) -> bool {
        matches!(
            lock_unpoison(&self.state).phase,
            CorestoreIoPhase::Closing | CorestoreIoPhase::Closed
        )
    }

    fn wait_closed(&self) {
        let mut state = lock_unpoison(&self.state);
        while state.phase == CorestoreIoPhase::Closing {
            state = self.wait(state);
        }
        debug_assert_eq!(state.phase, CorestoreIoPhase::Closed);
    }

    fn is_suspended(&self) -> bool {
        matches!(
            lock_unpoison(&self.state).phase,
            CorestoreIoPhase::Suspending | CorestoreIoPhase::Suspended | CorestoreIoPhase::Resuming
        )
    }
}

fn corestore_closed_error() -> HypercoreError {
    HypercoreError::InvalidOperation {
        context: "Corestore storage is closed".into(),
    }
}

struct CorestoreIoGuard<'a> {
    gate: &'a CorestoreIoGate,
}

impl Drop for CorestoreIoGuard<'_> {
    fn drop(&mut self) {
        let mut state = lock_unpoison(&self.gate.state);
        debug_assert!(state.active != 0);
        state.active = state.active.saturating_sub(1);
        if state.active == 0 {
            self.gate.changed.notify_all();
        }
    }
}

struct CorestoreDb {
    root: PathBuf,
    db: StdRwLock<Option<DB>>,
    sync: bool,
    blob_file_size: u64,
    id: Option<String>,
    allow_backup: bool,
    read_only: bool,
    secondary_path: Option<PathBuf>,
    device_file: StdMutex<Option<CorestoreDeviceFile>>,
    tree_cache: Arc<CorestoreTreeCache>,
    snapshots: StdMutex<Vec<Weak<CorestoreSnapshotReader>>>,
    io: CorestoreIoGate,
    write_lock: StdMutex<()>,
}

impl Drop for CorestoreDb {
    fn drop(&mut self) {
        // Explicit root close normally handles this. This fallback also cleans
        // secondary-instance scratch state when open fails after RocksDB starts
        // or a low-level owner is dropped without calling close().
        let slot = self
            .db
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        drop(slot.take());
        if let Some(secondary_path) = self.secondary_path.as_ref() {
            let _ = std::fs::remove_dir_all(secondary_path);
        }
    }
}

struct CorestoreDbAccess<'a> {
    guard: RwLockReadGuard<'a, Option<DB>>,
}

impl Deref for CorestoreDbAccess<'_> {
    type Target = DB;

    #[allow(clippy::expect_used)]
    fn deref(&self) -> &Self::Target {
        // `CorestoreDb::access` checks this exact guard before constructing
        // the wrapper. The held read guard prevents the Option from changing.
        self.guard
            .as_ref()
            .expect("CorestoreDbAccess is only constructed for an open database")
    }
}

impl CorestoreDbAccess<'_> {
    fn cf(&self) -> Result<&rocksdb::ColumnFamily, HypercoreError> {
        self.cf_handle(COLUMN_FAMILY)
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Corestore RocksDB column family is missing".into(),
            })
    }
}

#[derive(Debug, Clone, Copy)]
struct CorestoreCf;

trait CorestoreReader: Send + Sync + fmt::Debug {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, HypercoreError>;
    fn scan_prefix(&self, prefix: &[u8]) -> Result<CorestoreRows, HypercoreError>;

    fn for_each_prefix(
        &self,
        prefix: &[u8],
        visitor: &mut CorestoreKeyValueVisitor<'_>,
    ) -> Result<(), HypercoreError> {
        for (key, value) in self.scan_prefix(prefix)? {
            visitor(&key, &value)?;
        }
        Ok(())
    }
}

#[derive(Debug)]
struct CorestoreBitfieldProvider {
    reader: Arc<dyn CorestoreReader>,
    data_pointer: u64,
    mark: bool,
}

impl BitfieldPageProvider for CorestoreBitfieldProvider {
    fn load_page(&self, page: u64) -> Result<Option<Vec<u8>>, HypercoreError> {
        let key = if self.mark {
            key_mark(self.data_pointer, page)
        } else {
            key_bitfield(self.data_pointer, page)
        };
        let Some(value) = self.reader.get(&key)? else {
            return Ok(None);
        };
        if value.len() != BITFIELD_PAGE_BYTES as usize {
            return Err(HypercoreError::CorruptStorage {
                store: if self.mark {
                    Store::Mark
                } else {
                    Store::Bitfield
                },
                context: Some(format!("Corestore page {page} has {} bytes", value.len())),
            });
        }
        Ok(Some(value))
    }

    fn load_all_pages(&self) -> Result<Vec<(u64, Vec<u8>)>, HypercoreError> {
        read_pages(self.reader.as_ref(), self.data_pointer, self.mark)
    }

    fn for_each_page(
        &self,
        visitor: &mut crate::bitfield::BitfieldPageVisitor<'_>,
    ) -> Result<(), HypercoreError> {
        let prefix = if self.mark {
            key_mark_prefix(self.data_pointer)
        } else {
            key_bitfield_prefix(self.data_pointer)
        };
        self.reader.for_each_prefix(&prefix, &mut |key, value| {
            let index = if self.mark {
                decode_index_uint_tail(key, prefix.len())?
            } else {
                let (index, kind) = decode_two_index_uints_tail(key, prefix.len())?;
                if kind != 0 {
                    return Err(corrupt_key("unsupported bitfield page type"));
                }
                index
            };
            if value.len() != BITFIELD_PAGE_BYTES as usize {
                return Err(HypercoreError::CorruptStorage {
                    store: if self.mark {
                        Store::Mark
                    } else {
                        Store::Bitfield
                    },
                    context: Some(format!("Corestore page {index} has {} bytes", value.len())),
                });
            }
            visitor(index, value)
        })
    }
}

#[derive(Debug)]
enum SnapshotCommand {
    Get {
        key: Vec<u8>,
        reply: mpsc::SyncSender<Result<Option<Vec<u8>>, String>>,
    },
    ScanPrefix {
        prefix: Vec<u8>,
        reply: SnapshotRowsReply,
    },
    ScanPrefixPage {
        prefix: Vec<u8>,
        after: Option<Vec<u8>>,
        limit: usize,
        reply: SnapshotRowsReply,
    },
    Stop,
}

fn reject_snapshot_command(command: SnapshotCommand, context: String) {
    match command {
        SnapshotCommand::Get { reply, .. } => {
            let _ = reply.send(Err(context));
        }
        SnapshotCommand::ScanPrefix { reply, .. } => {
            let _ = reply.send(Err(context));
        }
        SnapshotCommand::ScanPrefixPage { reply, .. } => {
            let _ = reply.send(Err(context));
        }
        SnapshotCommand::Stop => {}
    }
}

/// RocksDB snapshots borrow their DB handle. Keep both on a dedicated worker
/// thread so the snapshot can own one stable sequence point without unsafe
/// self-references or checkpoint-directory copies.
struct CorestoreSnapshotReader {
    tx: mpsc::SyncSender<SnapshotCommand>,
    worker: StdMutex<Option<JoinHandle<()>>>,
}

impl fmt::Debug for CorestoreSnapshotReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CorestoreSnapshotReader")
            .finish_non_exhaustive()
    }
}

impl CorestoreSnapshotReader {
    fn new(db: &Arc<CorestoreDb>) -> Result<Arc<Self>, HypercoreError> {
        let (tx, rx) = mpsc::sync_channel(SNAPSHOT_COMMAND_QUEUE);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let worker_db = Arc::clone(db);
        let worker = std::thread::Builder::new()
            .name("hypercore-corestore-snapshot".into())
            .spawn(move || {
                let opening_io = match worker_db.enter_io() {
                    Ok(guard) => guard,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error.to_string()));
                        return;
                    }
                };
                // Keep this read guard for the full worker lifetime. The snapshot
                // borrows RocksDB, so root close first stops every registered
                // snapshot worker and only then takes the DB write guard to drop it.
                let db = match worker_db.access() {
                    Ok(db) => db,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error.to_string()));
                        return;
                    }
                };
                let snapshot = db.snapshot();
                let cf = match db.cf() {
                    Ok(cf) => cf,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error.to_string()));
                        return;
                    }
                };
                drop(opening_io);
                let _ = ready_tx.send(Ok(()));
                while let Ok(command) = rx.recv() {
                    let command = match command {
                        SnapshotCommand::Stop => break,
                        command => command,
                    };
                    let _io = match worker_db.enter_io() {
                        Ok(guard) => guard,
                        Err(error) => {
                            reject_snapshot_command(command, error.to_string());
                            continue;
                        }
                    };
                    match command {
                        SnapshotCommand::Get { key, reply } => {
                            let result =
                                snapshot.get_cf(cf, key).map_err(|error| error.to_string());
                            let _ = reply.send(result);
                        }
                        SnapshotCommand::ScanPrefix { prefix, reply } => {
                            let mut rows = Vec::new();
                            let mut failed = None;
                            for row in snapshot
                                .iterator_cf(cf, IteratorMode::From(&prefix, Direction::Forward))
                            {
                                match row {
                                    Ok((key, value)) => {
                                        if !key.starts_with(&prefix) {
                                            break;
                                        }
                                        rows.push((key.into_vec(), value.into_vec()));
                                    }
                                    Err(error) => {
                                        failed = Some(error.to_string());
                                        break;
                                    }
                                }
                            }
                            let _ = reply.send(failed.map_or_else(|| Ok(rows), Err));
                        }
                        SnapshotCommand::ScanPrefixPage {
                            prefix,
                            after,
                            limit,
                            reply,
                        } => {
                            let start = after.as_deref().unwrap_or(&prefix);
                            let mut rows = Vec::with_capacity(limit);
                            let mut failed = None;
                            for row in snapshot
                                .iterator_cf(cf, IteratorMode::From(start, Direction::Forward))
                            {
                                match row {
                                    Ok((key, value)) => {
                                        if !key.starts_with(&prefix) {
                                            break;
                                        }
                                        if after
                                            .as_deref()
                                            .is_some_and(|previous| key.as_ref() <= previous)
                                        {
                                            continue;
                                        }
                                        rows.push((key.into_vec(), value.into_vec()));
                                        if rows.len() == limit {
                                            break;
                                        }
                                    }
                                    Err(error) => {
                                        failed = Some(error.to_string());
                                        break;
                                    }
                                }
                            }
                            let _ = reply.send(failed.map_or_else(|| Ok(rows), Err));
                        }
                        SnapshotCommand::Stop => break,
                    }
                }
            })?;
        ready_rx
            .recv()
            .map_err(|_| HypercoreError::InvalidOperation {
                context: "Corestore snapshot worker exited during initialization".into(),
            })?
            .map_err(|context| HypercoreError::InvalidOperation { context })?;
        let reader = Arc::new(Self {
            tx,
            worker: StdMutex::new(Some(worker)),
        });
        db.register_snapshot(&reader);
        Ok(reader)
    }

    fn request<T>(
        &self,
        build: impl FnOnce(mpsc::SyncSender<Result<T, String>>) -> SnapshotCommand,
    ) -> Result<T, HypercoreError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(build(reply_tx))
            .map_err(|_| HypercoreError::InvalidOperation {
                context: "Corestore snapshot worker is closed".into(),
            })?;
        reply_rx
            .recv()
            .map_err(|_| HypercoreError::InvalidOperation {
                context: "Corestore snapshot worker closed before replying".into(),
            })?
            .map_err(|context| HypercoreError::InvalidOperation { context })
    }

    fn shutdown(&self) {
        let worker = lock_unpoison(&self.worker).take();
        if let Some(worker) = worker {
            let _ = self.tx.send(SnapshotCommand::Stop);
            let _ = worker.join();
        }
    }
}

impl CorestoreReader for CorestoreSnapshotReader {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, HypercoreError> {
        self.request(|reply| SnapshotCommand::Get {
            key: key.to_vec(),
            reply,
        })
    }

    fn scan_prefix(&self, prefix: &[u8]) -> Result<CorestoreRows, HypercoreError> {
        let rows = self.request(|reply| SnapshotCommand::ScanPrefix {
            prefix: prefix.to_vec(),
            reply,
        })?;
        Ok(rows
            .into_iter()
            .map(|(key, value)| (key.into_boxed_slice(), value.into_boxed_slice()))
            .collect())
    }

    fn for_each_prefix(
        &self,
        prefix: &[u8],
        visitor: &mut CorestoreKeyValueVisitor<'_>,
    ) -> Result<(), HypercoreError> {
        let mut after = None;
        loop {
            let page_after = after.take();
            let rows = self.request(|reply| SnapshotCommand::ScanPrefixPage {
                prefix: prefix.to_vec(),
                after: page_after,
                limit: SNAPSHOT_PREFIX_PAGE_ROWS,
                reply,
            })?;
            if rows.is_empty() {
                return Ok(());
            }
            for (key, value) in rows {
                visitor(&key, &value)?;
                after = Some(key);
            }
        }
    }
}

impl Drop for CorestoreSnapshotReader {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Debug, Clone)]
enum CorestoreOp {
    // Batches are cloned to maintain atom overlays and prepared commits. Share
    // immutable operation payloads so those logical snapshots do not duplicate
    // block/header values.
    Put(Arc<[u8]>, Arc<[u8]>),
    Delete(Arc<[u8]>),
    DeleteRange(Arc<[u8]>, Arc<[u8]>),
}

/// Logical RocksDB batch kept in safe Rust until the actual database commit.
///
/// Keeping the operations here instead of inside RocksDB's opaque WriteBatch
/// lets SharedAtom concatenate several per-core publications into one physical
/// write without using the native FFI from this crate.
#[derive(Debug, Clone, Default)]
pub(crate) struct CorestoreBatch {
    // Overlay snapshots, prepared commits, and Corestore snapshots frequently
    // need the same immutable logical operations at once. Share that operation
    // list and copy it only if one of those views later diverges.
    ops: Arc<Vec<CorestoreOp>>,
}

impl CorestoreBatch {
    fn put_cf<C, K: AsRef<[u8]>, V: AsRef<[u8]>>(&mut self, _cf: C, key: K, value: V) {
        Arc::make_mut(&mut self.ops).push(CorestoreOp::Put(
            Arc::from(key.as_ref()),
            Arc::from(value.as_ref()),
        ));
    }

    fn delete_cf<C, K: AsRef<[u8]>>(&mut self, _cf: C, key: K) {
        Arc::make_mut(&mut self.ops).push(CorestoreOp::Delete(Arc::from(key.as_ref())));
    }

    fn delete_range_cf<C, K: AsRef<[u8]>>(&mut self, _cf: C, from: K, to: K) {
        Arc::make_mut(&mut self.ops).push(CorestoreOp::DeleteRange(
            Arc::from(from.as_ref()),
            Arc::from(to.as_ref()),
        ));
    }

    fn append_owned(&mut self, other: Self) {
        let target = Arc::make_mut(&mut self.ops);
        match Arc::try_unwrap(other.ops) {
            Ok(mut source) => target.append(&mut source),
            Err(source) => target.extend(source.iter().cloned()),
        }
    }

    fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }
}

/// Read-through view used by HypercoreStorage atoms. Each participating core
/// owns one logical batch, while all atomized sessions in the same Corestore
/// read through the union of those unflushed batches before falling back to
/// RocksDB. This is the storage-level equivalent of hypercore-storage's View.
#[derive(Debug, Clone, Default)]
struct CorestoreOverlayEntry {
    staged: CorestoreBatch,
    direct: CorestoreBatch,
}

impl CorestoreOverlayEntry {
    fn is_empty(&self) -> bool {
        self.staged.is_empty() && self.direct.is_empty()
    }
}

#[derive(Debug, Default)]
struct CorestoreOverlayState {
    // Sequence order is the visibility order. Keep it as the primary index so
    // reads can walk newest-to-oldest without allocating and sorting a scratch
    // vector on every lookup. Staged and direct operations are retained
    // separately so refreshing a checkpoint does not clone an ever-growing
    // direct-operation suffix.
    by_sequence: BTreeMap<u64, (u64, CorestoreOverlayEntry)>,
    owner_sequence: HashMap<u64, u64>,
}

#[derive(Debug)]
struct CorestoreOverlayReader {
    base: Arc<dyn CorestoreReader>,
    batches: StdMutex<CorestoreOverlayState>,
    sequence: AtomicU64,
    owners: AtomicU64,
}

impl CorestoreOverlayReader {
    fn new(base: Arc<dyn CorestoreReader>) -> Arc<Self> {
        Arc::new(Self {
            base,
            batches: StdMutex::new(CorestoreOverlayState::default()),
            sequence: AtomicU64::new(0),
            owners: AtomicU64::new(1),
        })
    }

    fn allocate_owner(&self) -> u64 {
        self.owners.fetch_add(1, Ordering::Relaxed)
    }

    fn replace(&self, owner: u64, batch: CorestoreBatch) {
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        let mut batches = self
            .batches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(previous) = batches.owner_sequence.insert(owner, sequence) {
            batches.by_sequence.remove(&previous);
        }
        batches.by_sequence.insert(
            sequence,
            (
                owner,
                CorestoreOverlayEntry {
                    staged: batch,
                    direct: CorestoreBatch::default(),
                },
            ),
        );
    }

    fn replace_staged(&self, owner: u64, staged: CorestoreBatch) {
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        let mut batches = self
            .batches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let direct = batches
            .owner_sequence
            .insert(owner, sequence)
            .and_then(|previous| batches.by_sequence.remove(&previous))
            .map_or_else(CorestoreBatch::default, |(_, entry)| entry.direct);
        let entry = CorestoreOverlayEntry { staged, direct };
        if entry.is_empty() {
            batches.owner_sequence.remove(&owner);
        } else {
            batches.by_sequence.insert(sequence, (owner, entry));
        }
    }

    #[cfg(test)]
    fn append(&self, owner: u64, batch: CorestoreBatch) {
        match Arc::try_unwrap(batch.ops) {
            Ok(ops) => self.append_ops(owner, ops),
            Err(ops) => self.append_ops(owner, ops.iter().cloned()),
        }
    }

    fn append_cloned(&self, owner: u64, batch: &CorestoreBatch) {
        self.append_ops(owner, batch.ops.iter().cloned());
    }

    fn append_op(&self, owner: u64, op: CorestoreOp) {
        self.append_ops(owner, std::iter::once(op));
    }

    fn append_ops(&self, owner: u64, ops: impl IntoIterator<Item = CorestoreOp>) {
        let mut ops = ops.into_iter().peekable();
        if ops.peek().is_none() {
            return;
        }
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        let mut batches = self
            .batches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut entry = batches
            .owner_sequence
            .insert(owner, sequence)
            .and_then(|previous| batches.by_sequence.remove(&previous))
            .map_or_else(CorestoreOverlayEntry::default, |(_, entry)| entry);
        Arc::make_mut(&mut entry.direct.ops).extend(ops);
        batches.by_sequence.insert(sequence, (owner, entry));
    }

    fn remove(&self, owner: u64) {
        let mut batches = self
            .batches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(sequence) = batches.owner_sequence.remove(&owner) {
            batches.by_sequence.remove(&sequence);
        }
    }

    fn frozen(&self, base: Arc<dyn CorestoreReader>) -> Arc<Self> {
        // CorestoreBatch operation lists are immutable/COW, so freezing an atom
        // view only needs to clone the small sequence map and Arc handles. Avoid
        // concatenating every staged/direct operation into scratch vectors.
        let by_sequence = self
            .batches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .by_sequence
            .clone();
        Arc::new(Self {
            base,
            batches: StdMutex::new(CorestoreOverlayState {
                by_sequence,
                // Frozen readers are never mutated, so an owner lookup index
                // would only duplicate bookkeeping that reads do not consult.
                owner_sequence: HashMap::new(),
            }),
            sequence: AtomicU64::new(0),
            owners: AtomicU64::new(1),
        })
    }
}

impl CorestoreReader for CorestoreOverlayReader {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, HypercoreError> {
        let batches = self
            .batches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (_, entry) in batches.by_sequence.values().rev() {
            for op in entry
                .direct
                .ops
                .iter()
                .rev()
                .chain(entry.staged.ops.iter().rev())
            {
                match op {
                    CorestoreOp::Put(candidate, value) if candidate.as_ref() == key => {
                        return Ok(Some(value.to_vec()));
                    }
                    CorestoreOp::Delete(candidate) if candidate.as_ref() == key => {
                        return Ok(None);
                    }
                    CorestoreOp::DeleteRange(from, to)
                        if from.as_ref() <= key && key < to.as_ref() =>
                    {
                        return Ok(None);
                    }
                    _ => {}
                }
            }
        }
        drop(batches);
        self.base.get(key)
    }

    fn scan_prefix(&self, prefix: &[u8]) -> Result<CorestoreRows, HypercoreError> {
        let mut rows = Vec::new();
        self.for_each_prefix(prefix, &mut |key, value| {
            rows.push((Box::from(key), Box::from(value)));
            Ok(())
        })?;
        Ok(rows)
    }

    fn for_each_prefix(
        &self,
        prefix: &[u8],
        visitor: &mut CorestoreKeyValueVisitor<'_>,
    ) -> Result<(), HypercoreError> {
        #[derive(Debug)]
        struct Exact {
            order: u64,
            value: Option<Arc<[u8]>>,
        }

        #[derive(Debug)]
        struct RangeDelete {
            start: Arc<[u8]>,
            end: Arc<[u8]>,
            order: u64,
        }

        struct RangeDeletes {
            pending: std::iter::Peekable<std::vec::IntoIter<RangeDelete>>,
            // Highest operation order first. Expired lower-order ranges may stay
            // buried until they reach the top, which is harmless because they
            // cannot affect the latest active delete decision.
            active: BinaryHeap<(u64, Arc<[u8]>)>,
        }

        impl RangeDeletes {
            fn latest(&mut self, key: &[u8]) -> Option<u64> {
                while self
                    .pending
                    .peek()
                    .is_some_and(|range| range.start.as_ref() <= key)
                {
                    let Some(range) = self.pending.next() else {
                        break;
                    };
                    self.active.push((range.order, range.end));
                }
                while self
                    .active
                    .peek()
                    .is_some_and(|(_, end)| end.as_ref() <= key)
                {
                    self.active.pop();
                }
                self.active.peek().map(|(order, _)| *order)
            }
        }

        let mut exact = BTreeMap::<Arc<[u8]>, Exact>::new();
        let mut ranges = Vec::new();
        let mut order = 0u64;
        {
            let batches = self
                .batches
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for (_, entry) in batches.by_sequence.values() {
                for op in entry.staged.ops.iter().chain(entry.direct.ops.iter()) {
                    order =
                        order
                            .checked_add(1)
                            .ok_or_else(|| HypercoreError::InvalidOperation {
                                context: "Corestore overlay operation order overflow".into(),
                            })?;
                    match op {
                        CorestoreOp::Put(key, value) if key.starts_with(prefix) => {
                            exact.insert(
                                key.clone(),
                                Exact {
                                    order,
                                    value: Some(value.clone()),
                                },
                            );
                        }
                        CorestoreOp::Delete(key) if key.starts_with(prefix) => {
                            exact.insert(key.clone(), Exact { order, value: None });
                        }
                        CorestoreOp::DeleteRange(from, to)
                            if to.as_ref() > prefix
                                && (from.as_ref() <= prefix || from.starts_with(prefix)) =>
                        {
                            ranges.push(RangeDelete {
                                start: from.clone(),
                                end: to.clone(),
                                order,
                            });
                        }
                        _ => {}
                    }
                }
            }
        }
        ranges.sort_unstable_by(|a, b| a.start.cmp(&b.start).then_with(|| a.order.cmp(&b.order)));
        let mut ranges = RangeDeletes {
            pending: ranges.into_iter().peekable(),
            active: BinaryHeap::new(),
        };
        let mut exact = exact.into_iter().peekable();

        let emit_exact = |key: &Arc<[u8]>,
                          exact: &Exact,
                          ranges: &mut RangeDeletes,
                          visitor: &mut CorestoreKeyValueVisitor<'_>|
         -> Result<(), HypercoreError> {
            if ranges
                .latest(key)
                .is_some_and(|range_order| range_order > exact.order)
            {
                return Ok(());
            }
            if let Some(value) = exact.value.as_deref() {
                visitor(key, value)?;
            }
            Ok(())
        };

        self.base
            .for_each_prefix(prefix, &mut |base_key, base_value| {
                while exact.peek().is_some_and(|(key, _)| key.as_ref() < base_key) {
                    let Some((key, value)) = exact.next() else {
                        break;
                    };
                    emit_exact(&key, &value, &mut ranges, visitor)?;
                }

                if exact
                    .peek()
                    .is_some_and(|(key, _)| key.as_ref() == base_key)
                {
                    let Some((key, value)) = exact.next() else {
                        return Ok(());
                    };
                    let range_order = ranges.latest(base_key);
                    if range_order.is_none_or(|range_order| value.order > range_order)
                        && let Some(overlay_value) = value.value.as_deref()
                    {
                        visitor(&key, overlay_value)?;
                    }
                    return Ok(());
                }

                if ranges.latest(base_key).is_none() {
                    visitor(base_key, base_value)?;
                }
                Ok(())
            })?;

        for (key, value) in exact {
            emit_exact(&key, &value, &mut ranges, visitor)?;
        }
        Ok(())
    }
}

/// Opaque shared atom handle. A SharedAtom creates one of these per physical
/// Corestore and reuses it for every core participating in the transaction.
#[derive(Debug, Clone)]
pub(crate) struct CorestoreAtom {
    db: Arc<CorestoreDb>,
    view: Arc<CorestoreOverlayReader>,
}

#[derive(Debug, Clone)]
struct StagedCommit {
    batch: CorestoreBatch,
    binding: CoreBinding,
    timestamp: u64,
    tree_length: u64,
    data_length: u64,
    user_data: Arc<HashMap<String, Arc<[u8]>>>,
    group: Option<GroupRecord>,
}

#[derive(Debug)]
struct BlockCommitChanges {
    truncate_from: Option<u64>,
    blocks: Vec<(u64, Option<Box<[u8]>>)>,
}

#[derive(Debug, Clone, Copy)]
struct DataChangeRange {
    start: u64,
    end: u64,
    empty: bool,
}

#[derive(Debug, Clone)]
enum PendingBlockOp {
    Put(u64, Vec<u8>),
    DeleteRange(u64, Option<u64>),
}

#[derive(Debug)]
struct CorestoreTransaction {
    tree_undo: BTreeMap<u64, Option<TreeMeta>>,
    group_key_before: Option<[u8; 32]>,
    pending_len: usize,
    data_overlay_checkpoint: Option<(usize, u64)>,
    staged: Option<StagedCommit>,
    direct: CorestoreBatch,
}

/// Opaque prepared Corestore publication used by SharedAtom.
#[derive(Debug, Clone)]
pub(crate) struct PreparedCorestoreCommit {
    db: Arc<CorestoreDb>,
    // Preserve staged-then-direct publication order without concatenating the
    // two logical operation lists into another temporary Vec.
    batches: [CorestoreBatch; 2],
}

#[derive(Debug)]
struct CorestoreDeviceFile {
    file: File,
    wait: bool,
}

impl CorestoreDeviceFile {
    fn open(root: &Path, config: &CorestoreConfig) -> Result<Option<Self>, HypercoreError> {
        // device-file's backup escape hatch is only lock-free when the caller
        // is not explicitly waiting. `wait + allowBackup` still opens/locks the
        // DeviceFile in HypercoreStorage, so preserve that observable blocking
        // behavior here.
        if (config.allow_backup || config.read_only) && !config.wait {
            return Ok(None);
        }
        let path = root.join("CORESTORE");
        let mut file = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(&path)
                {
                    Ok(file) => {
                        let initialized = (move || -> Result<Self, HypercoreError> {
                            Self::lock(&file, config.wait)?;
                            let mut device = Self {
                                file,
                                wait: config.wait,
                            };
                            device.write_new(config)?;
                            Ok(device)
                        })();
                        match initialized {
                            Ok(device) => return Ok(Some(device)),
                            Err(error) => {
                                // We exclusively created this DeviceFile. Do not leave an
                                // empty/partial file that a later open could mistake for a
                                // valid legacy DeviceFile with optional fields omitted.
                                let _ = std::fs::remove_file(&path);
                                return Err(error);
                            }
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                        OpenOptions::new().read(true).write(true).open(&path)?
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
        };
        Self::lock(&file, config.wait)?;
        Self::verify(&mut file, config)?;
        Ok(Some(Self {
            file,
            wait: config.wait,
        }))
    }

    fn lock(file: &File, wait: bool) -> Result<(), HypercoreError> {
        if wait {
            file.lock().map_err(|source| HypercoreError::IO {
                context: Some("Could not acquire CORESTORE DeviceFile lock".into()),
                source,
            })
        } else {
            file.try_lock().map_err(|error| HypercoreError::IO {
                context: Some("Could not acquire CORESTORE DeviceFile lock".into()),
                source: std::io::Error::new(std::io::ErrorKind::WouldBlock, error),
            })
        }
    }

    fn suspend(&self) -> Result<(), HypercoreError> {
        self.file.unlock().map_err(|source| HypercoreError::IO {
            context: Some("Could not suspend CORESTORE DeviceFile lock".into()),
            source,
        })
    }

    fn resume(&self) -> Result<(), HypercoreError> {
        Self::lock(&self.file, self.wait)
    }

    fn write_new(&mut self, config: &CorestoreConfig) -> Result<(), HypercoreError> {
        let metadata = self.file.metadata()?;
        let created = now_millis();
        let mut body = String::new();
        if let Some(id) = config.id.as_deref() {
            body.push_str(&format!("id={id}\n"));
        }
        body.push_str(&format!("device/platform={}\n", device_platform()));
        body.push_str(&format!("device/inode={}\n", device_inode(&metadata)));
        body.push_str(&format!("device/created={created}\n"));
        if body.len() as u64 > MAX_DEVICE_FILE_BYTES {
            return Err(device_file_error("configured id makes the file too large"));
        }
        // device-file treats xattrs as optional. Rust creates the valid
        // no-xattr form so no extra native dependency is needed here.
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(body.as_bytes())?;
        self.file.sync_all()?;
        Ok(())
    }

    fn verify(file: &mut File, config: &CorestoreConfig) -> Result<(), HypercoreError> {
        if file.metadata()?.len() > MAX_DEVICE_FILE_BYTES {
            return Err(device_file_error("file is too large"));
        }
        let mut text = String::new();
        file.seek(SeekFrom::Start(0))?;
        file.take(MAX_DEVICE_FILE_BYTES + 1)
            .read_to_string(&mut text)?;
        if text.len() as u64 > MAX_DEVICE_FILE_BYTES {
            return Err(device_file_error("file is too large"));
        }
        let mut values = HashMap::<String, String>::new();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            values.insert(key.trim().to_string(), value.trim().to_string());
        }

        if let Some(expected) = config.id.as_deref()
            && let Some(actual) = values.get("id")
            && actual != expected
        {
            return Err(device_file_error(format!(
                "id has changed. Was {actual}, is {expected}"
            )));
        }
        if let Some(platform) = values.get("device/platform")
            && !platform.is_empty()
            && platform != device_platform()
        {
            return Err(device_file_error("was made on different platform"));
        }

        let metadata = file.metadata()?;
        if let Some(inode) = values
            .get("device/inode")
            .and_then(|value| value.parse::<u64>().ok())
            && inode != 0
            && inode != device_inode(&metadata)
        {
            return Err(device_file_error("was moved unsafely"));
        }
        if let Some(created) = values
            .get("device/created")
            .and_then(|value| value.parse::<u64>().ok())
            && created != 0
        {
            let modified = metadata.modified().ok().and_then(system_time_millis);
            let born = metadata.created().ok().and_then(system_time_millis);
            let observed = match (modified, born) {
                (Some(modified), Some(born)) => modified.max(born),
                (Some(modified), None) => modified,
                (None, Some(born)) => born,
                (None, None) => created,
            };
            if observed.abs_diff(created) >= 5_000 {
                return Err(device_file_error("was modified"));
            }
        }

        // A JS-created Linux DeviceFile may contain device/attribute=original.
        // The attribute is an optional tamper signal in device-file; accepting
        // it without weakening the mandatory id/platform/inode/time checks is
        // preferable to requiring a non-vendored xattr crate in this backend.
        Ok(())
    }
}

fn device_file_error(message: impl AsRef<str>) -> HypercoreError {
    HypercoreError::InvalidOperation {
        context: format!("Invalid CORESTORE DeviceFile, {}", message.as_ref()),
    }
}

fn device_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

#[cfg(unix)]
fn device_inode(metadata: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.ino()
}

#[cfg(not(unix))]
fn device_inode(_metadata: &std::fs::Metadata) -> u64 {
    0
}

fn system_time_millis(time: SystemTime) -> Option<u64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
}

fn corestore_secondary_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "centeral-corestore-secondary-{}-{:016x}",
        std::process::id(),
        rand::random::<u64>()
    ))
}

impl fmt::Debug for CorestoreDb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CorestoreDb")
            .field("root", &self.root)
            .field("sync", &self.sync)
            .finish_non_exhaustive()
    }
}

impl CorestoreDb {
    fn open(
        root: PathBuf,
        config: &CorestoreConfig,
        concurrent_primary: bool,
    ) -> Result<Self, HypercoreError> {
        if config.read_only {
            if !root.exists() {
                return Err(HypercoreError::InvalidOperation {
                    context: "Read-only Corestore storage does not exist".into(),
                });
            }
        } else {
            std::fs::create_dir_all(&root)?;
        }
        let device_file = CorestoreDeviceFile::open(&root, config)?;
        let db_path = root.join("db");

        let mut db_options = Options::default();
        db_options.create_if_missing(true);
        db_options.create_missing_column_families(true);

        let mut block_options = BlockBasedOptions::default();
        block_options.set_block_size(8192);
        block_options.set_cache_index_and_filter_blocks(true);
        block_options.set_format_version(6);

        let mut cf_options = Options::default();
        cf_options.set_compression_type(DBCompressionType::None);
        cf_options.set_enable_blob_files(true);
        cf_options.set_min_blob_size(4096);
        cf_options.set_blob_file_size(config.blob_file_size);
        cf_options.set_enable_blob_gc(true);
        cf_options.set_blob_gc_age_cutoff(0.25);
        cf_options.set_blob_gc_force_threshold(1.0);
        cf_options.set_block_based_table_factory(&block_options);

        let mut default_cf_options = Options::default();
        default_cf_options.set_compression_type(DBCompressionType::None);
        let descriptors = [
            ColumnFamilyDescriptor::new("default", default_cf_options),
            ColumnFamilyDescriptor::new(COLUMN_FAMILY, cf_options),
        ];
        // RocksDB explicitly documents simultaneous Open + OpenForReadOnly as
        // undefined behavior. Corestore 7.12.3, however, permits a physical
        // read-only root beside an active writable root. Model that safely with
        // a RocksDB secondary, which is designed for concurrent read-only access
        // to a primary and never writes into the primary DB directory.
        let secondary_path = if config.read_only && concurrent_primary {
            db_options.set_max_open_files(-1);
            Some(corestore_secondary_path())
        } else {
            None
        };
        let opened = match secondary_path.as_ref() {
            Some(secondary_path) => DB::open_cf_descriptors_as_secondary(
                &db_options,
                &db_path,
                secondary_path,
                descriptors,
            ),
            None if config.read_only => {
                DB::open_cf_descriptors_read_only(&db_options, &db_path, descriptors, false)
            }
            None => DB::open_cf_descriptors(&db_options, &db_path, descriptors),
        };
        let db = match opened {
            Ok(db) => db,
            Err(error) => {
                if let Some(secondary_path) = secondary_path.as_ref() {
                    let _ = std::fs::remove_dir_all(secondary_path);
                } else if !config.read_only {
                    maybe_recover_later(&db_path, error.as_ref(), config.always_recover)?;
                }
                return Err(rocks_error(error));
            }
        };
        let this = Self {
            root,
            db: StdRwLock::new(Some(db)),
            sync: config.sync,
            blob_file_size: config.blob_file_size,
            id: config.id.clone(),
            allow_backup: config.allow_backup,
            read_only: config.read_only,
            secondary_path,
            device_file: StdMutex::new(device_file),
            tree_cache: CorestoreTreeCache::new(
                config.tree_cache_max_size,
                config.tree_cache_max_age_ms,
            ),
            snapshots: StdMutex::new(Vec::new()),
            io: CorestoreIoGate::new(),
            write_lock: StdMutex::new(()),
        };
        if config.read_only {
            if this.root.join("db").join("RECOVERING").exists() {
                return Err(HypercoreError::InvalidOperation {
                    context: "Read-only Corestore cannot perform pending recovery".into(),
                });
            }
        } else {
            // Recovery is entered before migration in HypercoreStorage. This
            // ordering matters for crash recovery markers and old-schema stores.
            this.maybe_recover()?;

            // hypercore-storage migration 0 is intentionally split in two. Store
            // open migrates only the legacy oplog metadata and leaves each core at
            // record version 0. The potentially large tree/bitfield/data files are
            // migrated lazily when that core is resumed below.
            this.migrate_legacy_store_v0()?;
        }
        if let Some(head) = this.read_store_head()?
            && head.version != SCHEMA_VERSION
        {
            return Err(HypercoreError::InvalidOperation {
                context: format!("Unsupported Corestore schema version {}", head.version),
            });
        }
        Ok(this)
    }

    fn migrate_legacy_store_v0(&self) -> Result<(), HypercoreError> {
        if self.get(&key_store_head())?.is_some() {
            return Ok(());
        }

        let core_dirs = legacy_core_directories(&self.root.join("cores"))?;

        let seed_path = self.root.join("primary-key");
        let seed = match File::open(&seed_path) {
            Ok(mut file) => {
                if file.metadata()?.len() != 32 {
                    return Err(HypercoreError::CorruptStorage {
                        store: Store::Oplog,
                        context: Some("Legacy Corestore primary-key must be 32 bytes".into()),
                    });
                }
                let mut seed = [0u8; 32];
                file.read_exact(&mut seed)?;
                Some(seed)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };

        let cf = self.cf()?;
        let mut batch = CorestoreBatch::default();
        let mut store_head = StoreHead {
            version: SCHEMA_VERSION,
            seed,
            ..StoreHead::default()
        };
        for directory in core_dirs {
            let Some((header, entries)) = read_legacy_oplog(&directory)? else {
                continue;
            };
            let dkey = discovery_key(&header.key);
            if store_head.default_discovery_key.is_none() {
                store_head.default_discovery_key = Some(dkey);
            }

            let core_pointer = store_head.cores;
            let data_pointer = store_head.datas;
            store_head.cores = advance_index_pointer(store_head.cores, "core pointer")?;
            store_head.datas = advance_index_pointer(store_head.datas, "data pointer")?;

            let mut user_data = header
                .user_data
                .iter()
                .map(|entry| (entry.key.clone(), entry.value.clone()))
                .collect::<BTreeMap<_, _>>();
            let mut tree_nodes = BTreeMap::<u64, TreeMeta>::new();

            let mut tree = HeadRecord {
                fork: header.tree.fork,
                length: header.tree.length,
                root_hash: header.tree.root_hash.as_ref().try_into().unwrap_or([0; 32]),
                signature: (!header.tree.signature.is_empty())
                    .then(|| header.tree.signature.to_vec()),
                timestamp: 0,
            };

            for entry in entries.iter() {
                if let Some(user) = &entry.user_data {
                    user_data.insert(user.key.clone(), user.value.clone());
                }
                for node in &entry.tree_nodes {
                    let meta = tree_meta_from_node(node)?;
                    tree_nodes.insert(node.index, meta);
                    batch.put_cf(
                        cf,
                        key_tree(data_pointer, node.index),
                        encode_tree_node(node.index, &meta),
                    );
                }
                if let Some(upgrade) = &entry.tree_upgrade {
                    if upgrade.ancestors != tree.length {
                        return Err(HypercoreError::InvalidOperation {
                            context: "Unflushed truncations not migrate-able atm".into(),
                        });
                    }
                    tree.length = upgrade.length;
                    tree.fork = upgrade.fork;
                    tree.root_hash = [0; 32];
                    tree.signature = Some(upgrade.signature.to_vec());
                }
            }

            let alias = match (
                user_data.remove("corestore/name"),
                user_data.remove("corestore/namespace"),
            ) {
                (Some(name), Some(namespace)) => Some(CoreAlias {
                    name: String::from_utf8_lossy(&name).into_owned(),
                    namespace: namespace.try_into().map_err(|_| {
                        HypercoreError::CorruptStorage {
                            store: Store::Oplog,
                            context: Some(
                                "Legacy Corestore alias namespace must be 32 bytes".into(),
                            ),
                        }
                    })?,
                }),
                (name, namespace) => {
                    if let Some(name) = name {
                        user_data.insert("corestore/name".into(), name);
                    }
                    if let Some(namespace) = namespace {
                        user_data.insert("corestore/namespace".into(), namespace);
                    }
                    None
                }
            };

            for (key, value) in user_data {
                batch.put_cf(cf, key_user_data(data_pointer, &key), value);
            }

            let auth = AuthRecord {
                key: header.key,
                discovery_key: dkey,
                manifest: header.manifest.clone(),
                key_pair: header.key_pair.clone(),
                encryption_key: None,
            };
            batch.put_cf(cf, key_auth(core_pointer), encode_auth(&auth)?);

            if tree.length != 0 {
                if tree.root_hash == [0; 32] {
                    let mut roots = Vec::new();
                    let mut root_indices = Vec::new();
                    flat_tree::full_roots(
                        tree.length
                            .checked_mul(2)
                            .ok_or_else(|| overflow("legacy tree length"))?,
                        &mut root_indices,
                    );
                    for index in root_indices {
                        let meta = match tree_nodes.get(&index).copied() {
                            Some(meta) => meta,
                            None => read_legacy_tree_meta(&directory.join("tree"), index)?
                                .ok_or_else(|| HypercoreError::CorruptStorage {
                                    store: Store::Tree,
                                    context: Some(format!("Missing legacy root tree node {index}")),
                                })?,
                        };
                        roots.push(Node::new(index, meta.hash.to_vec(), meta.size));
                    }
                    tree.root_hash
                        .copy_from_slice(Hash::tree(&roots).as_bytes());
                }
                batch.put_cf(cf, key_head(data_pointer), encode_head(&tree));
            }

            let record = CoreRecord {
                version: 0,
                core_pointer,
                data_pointer,
                alias: alias.clone(),
            };
            batch.put_cf(cf, key_core_by_dkey(&dkey), encode_core_record(&record));
            if let Some(alias) = &alias {
                batch.put_cf(cf, key_core_by_alias(alias), dkey);
            }
        }
        // Migration 0 always materializes the target store head, including
        // empty stores and stores whose legacy core oplogs cannot be resumed.
        // Returning without a v2 head leaves Rust unable to reopen a store JS
        // considers migrated.
        batch.put_cf(cf, key_store_head(), encode_store_head(&store_head));
        self.write(&batch)?;

        match std::fs::remove_file(self.root.join("primary-key")) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    fn access(&self) -> Result<CorestoreDbAccess<'_>, HypercoreError> {
        let guard = self
            .db
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_none() {
            return Err(corestore_closed_error());
        }
        Ok(CorestoreDbAccess { guard })
    }

    fn cf(&self) -> Result<CorestoreCf, HypercoreError> {
        if self.io.is_closed() {
            return Err(corestore_closed_error());
        }
        Ok(CorestoreCf)
    }

    fn enter_io(&self) -> Result<CorestoreIoGuard<'_>, HypercoreError> {
        self.io.enter()
    }

    fn register_snapshot(&self, snapshot: &Arc<CorestoreSnapshotReader>) {
        let mut snapshots = lock_unpoison(&self.snapshots);
        snapshots.retain(|snapshot| snapshot.strong_count() != 0);
        snapshots.push(Arc::downgrade(snapshot));
    }

    fn close(&self) -> Result<(), HypercoreError> {
        if !self.io.begin_close() {
            return Ok(());
        }

        // Snapshot workers retain a RocksDB snapshot and therefore a DB read
        // guard for their full lifetime. Drain them before taking the write
        // guard that removes the physical DB from this still-shared allocation.
        let snapshots = {
            let mut registered = lock_unpoison(&self.snapshots);
            let live = registered
                .iter()
                .filter_map(Weak::upgrade)
                .collect::<Vec<_>>();
            registered.clear();
            live
        };
        for snapshot in snapshots {
            snapshot.shutdown();
        }

        // rust-rocksdb closes its native database when DB is dropped. Stale
        // CorestoreHandle/core/atom Arcs keep only this wrapper alive and are
        // rejected by the I/O gate after the physical resources are released.
        let db = self
            .db
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        drop(db);
        if let Some(secondary_path) = self.secondary_path.as_ref() {
            let _ = std::fs::remove_dir_all(secondary_path);
        }
        // hypercore-storage 3.2.1 destroys the store-wide Xache after closing
        // RocksDB and closes DeviceFile last.
        self.tree_cache.destroy();
        drop(lock_unpoison(&self.device_file).take());
        self.io.finish_close();
        Ok(())
    }

    fn suspend(&self) -> Result<(), HypercoreError> {
        if !self.io.begin_suspend()? {
            return Ok(());
        }

        let result = (|| {
            if self.read_only {
                // Read-only and secondary RocksDB instances run no flush/compaction
                // work that needs pausing. The I/O gate itself still blocks callers.
                return Ok(());
            }
            let db = self.access()?;
            rocksdb_background_work(&db, true)?;
            let device_file = lock_unpoison(&self.device_file);
            if let Some(device_file) = device_file.as_ref()
                && let Err(error) = device_file.suspend()
            {
                let _ = rocksdb_background_work(&db, false);
                return Err(error);
            }
            Ok(())
        })();
        self.io.finish_suspend(result.is_ok());
        result
    }

    fn resume(&self) -> Result<(), HypercoreError> {
        if !self.io.begin_resume()? {
            return Ok(());
        }

        let result = (|| {
            let db = self.access()?;
            if self.read_only {
                if self.secondary_path.is_some() {
                    db.try_catch_up_with_primary().map_err(rocks_error)?;
                }
                return Ok(());
            }
            let device_file = lock_unpoison(&self.device_file);
            if let Some(device_file) = device_file.as_ref() {
                device_file.resume()?;
            }
            if let Err(error) = rocksdb_background_work(&db, false) {
                if let Some(device_file) = device_file.as_ref() {
                    let _ = device_file.suspend();
                }
                return Err(error);
            }
            Ok(())
        })();
        self.io.finish_resume(result.is_ok());
        result
    }

    fn is_suspended(&self) -> bool {
        self.io.is_suspended()
    }

    fn is_closed(&self) -> bool {
        self.io.is_closed()
    }

    fn wait_closed(&self) {
        self.io.wait_closed();
    }

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, HypercoreError> {
        let _io = self.enter_io()?;
        let db = self.access()?;
        db.get_cf(db.cf()?, key).map_err(rocks_error)
    }

    fn write(&self, batch: &CorestoreBatch) -> Result<(), HypercoreError> {
        self.write_batches(std::iter::once(batch))
    }

    fn write_batches<'a>(
        &self,
        batches: impl IntoIterator<Item = &'a CorestoreBatch>,
    ) -> Result<(), HypercoreError> {
        if self.read_only {
            return Err(HypercoreError::InvalidOperation {
                context: "Corestore storage is read-only".into(),
            });
        }
        let _io = self.enter_io()?;
        let db = self.access()?;
        let cf = db.cf()?;
        let batches_for_cache = batches.into_iter().collect::<Vec<_>>();
        let mut rocks = RocksWriteBatch::default();
        for batch in &batches_for_cache {
            for op in batch.ops.iter() {
                match op {
                    CorestoreOp::Put(key, value) => rocks.put_cf(cf, key.as_ref(), value.as_ref()),
                    CorestoreOp::Delete(key) => rocks.delete_cf(cf, key.as_ref()),
                    CorestoreOp::DeleteRange(from, to) => {
                        rocks.delete_range_cf(cf, from.as_ref(), to.as_ref())
                    }
                }
            }
        }
        let mut opts = WriteOptions::default();
        opts.set_sync(self.sync);
        let cache_write = self.tree_cache.begin_write();
        let write_result = db.write_opt(&rocks, &opts).map_err(rocks_error);
        for batch in batches_for_cache {
            for op in batch.ops.iter() {
                match op {
                    CorestoreOp::Put(key, _) | CorestoreOp::Delete(key) => {
                        self.tree_cache.invalidate_key(key.as_ref());
                    }
                    CorestoreOp::DeleteRange(from, to) => {
                        self.tree_cache.invalidate_range(from.as_ref(), to.as_ref());
                    }
                }
            }
        }
        drop(cache_write);
        write_result?;
        Ok(())
    }

    fn compact_range(&self, start: &[u8], end: &[u8]) -> Result<(), HypercoreError> {
        if self.read_only {
            return Err(HypercoreError::InvalidOperation {
                context: "Corestore storage is read-only".into(),
            });
        }
        let _io = self.enter_io()?;
        let db = self.access()?;
        let cf = db.cf()?;
        db.compact_range_cf(cf, Some(start), Some(end));
        Ok(())
    }

    fn scan_prefix(&self, prefix: &[u8]) -> Result<CorestoreRows, HypercoreError> {
        let _io = self.enter_io()?;
        let db = self.access()?;
        let cf = db.cf()?;
        let mut rows = Vec::new();
        for row in db.iterator_cf(cf, IteratorMode::From(prefix, Direction::Forward)) {
            let (key, value) = row.map_err(rocks_error)?;
            if !key.starts_with(prefix) {
                break;
            }
            rows.push((key, value));
        }
        Ok(rows)
    }

    fn read_store_head(&self) -> Result<Option<StoreHead>, HypercoreError> {
        self.get(&key_store_head())?
            .map(|value| decode_store_head(&value))
            .transpose()
    }

    fn maybe_recover(&self) -> Result<(), HypercoreError> {
        let marker = self.root.join("db").join("RECOVERING");
        if !marker.exists() {
            return Ok(());
        }
        let recovering = now_millis();
        let cf = self.cf()?;
        let prefix = key_parts(&[TL_CORE_BY_DKEY]);
        let mut batch = CorestoreBatch::default();
        let mut pending = 0usize;
        for (_, value) in self.scan_prefix(&prefix)? {
            let core = decode_core_record(&value)?;
            let hints_key = key_hints(core.data_pointer);
            let mut hints = self
                .get(&hints_key)?
                .map(|value| decode_hints(&value))
                .transpose()?
                .unwrap_or_default();
            hints.recovering = recovering;
            batch.put_cf(cf, hints_key, encode_hints(&hints));
            pending += 1;
            if pending >= 16 * 1024 {
                self.write(&batch)?;
                batch = CorestoreBatch::default();
                pending = 0;
            }
        }
        if pending != 0 {
            self.write(&batch)?;
        }
        std::fs::remove_file(marker)?;
        Ok(())
    }
}

fn should_recover(error: &str) -> bool {
    error
        .to_ascii_lowercase()
        .contains("sequence number is being set backwards")
}

fn maybe_recover_later(
    db_path: &Path,
    error: &str,
    always_recover: bool,
) -> Result<(), HypercoreError> {
    if !always_recover && !should_recover(error) {
        return Ok(());
    }
    std::fs::create_dir_all(db_path)?;
    std::fs::write(db_path.join("RECOVERING"), [])?;
    for entry in std::fs::read_dir(db_path)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().ends_with(".log") {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

impl CorestoreReader for CorestoreDb {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, HypercoreError> {
        CorestoreDb::get(self, key)
    }

    fn scan_prefix(&self, prefix: &[u8]) -> Result<CorestoreRows, HypercoreError> {
        CorestoreDb::scan_prefix(self, prefix)
    }

    fn for_each_prefix(
        &self,
        prefix: &[u8],
        visitor: &mut CorestoreKeyValueVisitor<'_>,
    ) -> Result<(), HypercoreError> {
        let _io = self.enter_io()?;
        let db = self.access()?;
        let cf = db.cf()?;
        for row in db.iterator_cf(cf, IteratorMode::From(prefix, Direction::Forward)) {
            let (key, value) = row.map_err(rocks_error)?;
            if !key.starts_with(prefix) {
                break;
            }
            visitor(&key, &value)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
enum DataPatch {
    Write { offset: u64, data: Arc<[u8]> },
    Zero { start: u64, end: u64 },
    // A fully shadowed patch whose payload can no longer affect the current
    // overlay or any active rollback checkpoint.
    Discarded,
}

#[derive(Debug)]
struct DataOverlay {
    base_len: u64,
    len: u64,
    patches: Vec<DataPatch>,
    // Disjoint visible ranges keyed by range start. The value is
    // (range_end, patch_index). This turns reads into O(log n + visible
    // segments) instead of replaying every historical patch.
    segments: BTreeMap<u64, (u64, usize)>,
    // Union of all overlay ranges. Keeping it merged makes the hot
    // "is this persisted block completely shadowed?" test O(log n).
    coverage: BTreeMap<u64, u64>,
    visible_segments: Vec<u32>,
    protected_prefix: Option<usize>,
}

impl DataOverlay {
    fn new(len: u64) -> Self {
        Self {
            base_len: len,
            len,
            patches: Vec::new(),
            segments: BTreeMap::new(),
            coverage: BTreeMap::new(),
            visible_segments: Vec::new(),
            protected_prefix: None,
        }
    }

    fn checkpoint(&mut self) -> (usize, u64) {
        let checkpoint = (self.patches.len(), self.len);
        self.protected_prefix = Some(checkpoint.0);
        checkpoint
    }

    fn restore(&mut self, checkpoint: (usize, u64)) {
        self.patches.truncate(checkpoint.0);
        self.len = checkpoint.1;
        self.protected_prefix = None;
        self.rebuild_index();
    }

    fn release_checkpoint(&mut self) {
        self.protected_prefix = None;
    }

    fn commit(&mut self, len: u64) {
        self.base_len = len;
        self.len = len;
        self.patches.clear();
        self.segments.clear();
        self.coverage.clear();
        self.visible_segments.clear();
        self.protected_prefix = None;
    }

    fn push(&mut self, patch: DataPatch) {
        let range = Self::patch_range(&patch);
        let patch_index = self.patches.len();
        self.patches.push(patch);
        self.visible_segments.push(0);
        if let Some((start, end)) = range {
            self.index_patch(start, end, patch_index);
        }
    }

    fn patch_range(patch: &DataPatch) -> Option<(u64, u64)> {
        let (start, end) = match patch {
            DataPatch::Write { offset, data } => (
                *offset,
                offset.checked_add(data.len() as u64).unwrap_or(u64::MAX),
            ),
            DataPatch::Zero { start, end } => (*start, *end),
            DataPatch::Discarded => return None,
        };
        (start < end).then_some((start, end))
    }

    fn rebuild_index(&mut self) {
        self.segments.clear();
        self.coverage.clear();
        self.visible_segments.clear();
        self.visible_segments.resize(self.patches.len(), 0);
        for patch_index in 0..self.patches.len() {
            if let Some((start, end)) = Self::patch_range(&self.patches[patch_index]) {
                self.index_patch(start, end, patch_index);
            }
        }
    }

    fn index_patch(&mut self, start: u64, end: u64, patch_index: usize) {
        debug_assert!(start < end);

        // Preserve the part of the preceding segment left of the new patch,
        // and remember a possible tail that extends beyond it.
        let mut trailing = None;
        if let Some((&segment_start, &(segment_end, segment_patch))) =
            self.segments.range(..=start).next_back()
            && segment_end > start
        {
            self.segments.remove(&segment_start);
            let keep_left = segment_start < start;
            let keep_tail = segment_end > end;
            if keep_left {
                self.segments.insert(segment_start, (start, segment_patch));
            }
            if keep_tail {
                trailing = Some((end, segment_end, segment_patch));
            }
            match (keep_left, keep_tail) {
                (false, false) => self.drop_visible_segment(segment_patch),
                (true, true) => self.visible_segments[segment_patch] += 1,
                _ => {}
            }
        }

        // Any segment starting inside the new range is hidden by this patch.
        // Only the last one can have a tail beyond `end` because segments are
        // disjoint.
        let protected_prefix = self.protected_prefix;
        let visible_segments = &mut self.visible_segments;
        let patches = &mut self.patches;
        for (_, (segment_end, segment_patch)) in self.segments.extract_if(start..end, |_, _| true) {
            if segment_end > end {
                // One visible segment is replaced by its right tail, so the
                // patch's reference count is unchanged.
                trailing = Some((end, segment_end, segment_patch));
            } else {
                Self::drop_visible_segment_parts(
                    visible_segments,
                    patches,
                    protected_prefix,
                    segment_patch,
                );
            }
        }

        self.segments.insert(start, (end, patch_index));
        self.visible_segments[patch_index] += 1;
        if let Some((tail_start, tail_end, tail_patch)) = trailing {
            self.segments.insert(tail_start, (tail_end, tail_patch));
        }
        self.add_coverage(start, end);
    }

    fn drop_visible_segment(&mut self, patch_index: usize) {
        Self::drop_visible_segment_parts(
            &mut self.visible_segments,
            &mut self.patches,
            self.protected_prefix,
            patch_index,
        );
    }

    fn drop_visible_segment_parts(
        visible_segments: &mut [u32],
        patches: &mut [DataPatch],
        protected_prefix: Option<usize>,
        patch_index: usize,
    ) {
        let count = &mut visible_segments[patch_index];
        debug_assert!(*count != 0);
        *count -= 1;
        if *count != 0 {
            return;
        }
        if protected_prefix.is_some_and(|protected_prefix| patch_index < protected_prefix) {
            return;
        }
        if matches!(patches[patch_index], DataPatch::Write { .. }) {
            patches[patch_index] = DataPatch::Discarded;
        }
    }

    fn add_coverage(&mut self, mut start: u64, mut end: u64) {
        if let Some((&prev_start, &prev_end)) = self.coverage.range(..=start).next_back()
            && prev_end >= start
        {
            start = prev_start;
            end = end.max(prev_end);
            self.coverage.remove(&prev_start);
        }

        while let Some((&range_start, _)) = self.coverage.range(start..=end).next() {
            if let Some(range_end) = self.coverage.remove(&range_start) {
                end = end.max(range_end);
            }
        }
        self.coverage.insert(start, end);
    }

    #[cfg(test)]
    fn covers(&self, start: u64, end: u64) -> bool {
        if start >= end {
            return true;
        }
        self.coverage
            .range(..=start)
            .next_back()
            .is_some_and(|(_, &covered_end)| covered_end >= end)
    }

    fn read_snapshot(
        &self,
        offset: u64,
        end: u64,
    ) -> Result<DataOverlayReadSnapshot, RandomAccessError> {
        let coverage_start = self
            .coverage
            .range(..=offset)
            .next_back()
            .filter(|&(_, &covered_end)| covered_end > offset)
            .map_or(offset, |(&covered_start, _)| covered_start);
        let coverage = self
            .coverage
            .range(coverage_start..end)
            .filter_map(|(&covered_start, &covered_end)| {
                let start = offset.max(covered_start);
                let stop = end.min(covered_end);
                (start < stop).then_some((start, stop))
            })
            .collect();
        let mut segments = Vec::new();

        let mut push_segment = |segment_start: u64,
                                segment_end: u64,
                                patch_index: usize|
         -> Result<(), RandomAccessError> {
            let start = offset.max(segment_start);
            let stop = end.min(segment_end);
            if start >= stop {
                return Ok(());
            }
            let patch = self.patches.get(patch_index).ok_or_else(|| {
                data_overlay_read_error("visible segment references a missing patch")
            })?;
            match patch {
                DataPatch::Write {
                    offset: patch_start,
                    data,
                } => segments.push(DataOverlayReadSegment::Write {
                    start,
                    end: stop,
                    patch_start: *patch_start,
                    data: data.clone(),
                }),
                DataPatch::Zero { .. } => {
                    segments.push(DataOverlayReadSegment::Zero { start, end: stop });
                }
                DataPatch::Discarded => {
                    return Err(data_overlay_read_error(
                        "visible segment references a discarded patch",
                    ));
                }
            }
            Ok(())
        };

        if let Some((&segment_start, &(segment_end, patch_index))) =
            self.segments.range(..offset).next_back()
            && segment_end > offset
        {
            push_segment(segment_start, segment_end, patch_index)?;
        }
        for (&segment_start, &(segment_end, patch_index)) in self.segments.range(offset..end) {
            push_segment(segment_start, segment_end, patch_index)?;
        }

        Ok(DataOverlayReadSnapshot {
            logical_len: self.len,
            base_len: self.base_len,
            read_start: offset,
            read_end: end,
            coverage,
            segments,
        })
    }

    #[cfg(test)]
    fn apply_segment(
        &self,
        segment_start: u64,
        segment_end: u64,
        patch_index: usize,
        offset: u64,
        end: u64,
        bytes: &mut [u8],
    ) {
        let start = offset.max(segment_start);
        let stop = end.min(segment_end);
        if start >= stop {
            return;
        }
        let dst = (start - offset) as usize;
        let amount = (stop - start) as usize;
        match &self.patches[patch_index] {
            DataPatch::Write {
                offset: patch_start,
                data,
            } => {
                let src = (start - patch_start) as usize;
                bytes[dst..dst + amount].copy_from_slice(&data[src..src + amount]);
            }
            DataPatch::Zero { .. } => bytes[dst..dst + amount].fill(0),
            DataPatch::Discarded => {
                unreachable!("visible data overlay segment references a discarded patch")
            }
        }
    }

    #[cfg(test)]
    fn apply(&self, offset: u64, bytes: &mut [u8]) {
        let end = offset.saturating_add(bytes.len() as u64);
        if offset >= end {
            return;
        }

        if let Some((&segment_start, &(segment_end, patch_index))) =
            self.segments.range(..offset).next_back()
            && segment_end > offset
        {
            self.apply_segment(segment_start, segment_end, patch_index, offset, end, bytes);
        }
        for (&segment_start, &(segment_end, patch_index)) in self.segments.range(offset..end) {
            self.apply_segment(segment_start, segment_end, patch_index, offset, end, bytes);
        }
    }
}

#[derive(Debug, Clone)]
enum DataOverlayReadSegment {
    Write {
        start: u64,
        end: u64,
        patch_start: u64,
        data: Arc<[u8]>,
    },
    Zero {
        start: u64,
        end: u64,
    },
}

#[derive(Debug, Clone)]
struct DataOverlayReadSnapshot {
    logical_len: u64,
    base_len: u64,
    read_start: u64,
    read_end: u64,
    coverage: Vec<(u64, u64)>,
    segments: Vec<DataOverlayReadSegment>,
}

impl DataOverlayReadSnapshot {
    fn covers(&self, start: u64, end: u64) -> bool {
        let start = start.max(self.read_start);
        let end = end.min(self.read_end);
        if start >= end {
            return true;
        }
        let index = self
            .coverage
            .partition_point(|&(range_start, _)| range_start <= start);
        index != 0 && self.coverage[index - 1].1 >= end
    }

    fn apply(&self, offset: u64, bytes: &mut [u8]) {
        for segment in &self.segments {
            match segment {
                DataOverlayReadSegment::Write {
                    start,
                    end,
                    patch_start,
                    data,
                } => {
                    let dst = (*start - offset) as usize;
                    let src = (*start - *patch_start) as usize;
                    let amount = (*end - *start) as usize;
                    bytes[dst..dst + amount].copy_from_slice(&data[src..src + amount]);
                }
                DataOverlayReadSegment::Zero { start, end } => {
                    let dst = (*start - offset) as usize;
                    let amount = (*end - *start) as usize;
                    bytes[dst..dst + amount].fill(0);
                }
            }
        }
    }
}

/// Lazy view of Hypercore's packed Data store.
///
/// Corestore already stores blocks as individually keyed values, so copying
/// every block into RandomAccessMemory on open wastes RAM and turns sparse
/// cores into dense byte buffers. This adapter resolves the byte range against
/// the current Merkle-size map and fetches only the blocks a caller reads.
/// Uncommitted writes stay in a small ordered overlay until CorestoreRuntime
/// publishes the matching authenticated checkpoint.
#[derive(Debug)]
struct CorestoreDataView {
    reader: Arc<dyn CorestoreReader>,
    data_pointer: u64,
    dependencies: Arc<StdMutex<Arc<[DependencyRecord]>>>,
    tree: CorestoreTreeView,
    tree_length: Arc<StdMutex<u64>>,
    overlay: Arc<StdMutex<DataOverlay>>,
}

impl CorestoreDataView {
    fn new(
        reader: Arc<dyn CorestoreReader>,
        data_pointer: u64,
        dependencies: Arc<StdMutex<Arc<[DependencyRecord]>>>,
        tree: CorestoreTreeView,
        tree_length: Arc<StdMutex<u64>>,
        overlay: Arc<StdMutex<DataOverlay>>,
    ) -> Self {
        Self {
            reader,
            data_pointer,
            dependencies,
            tree,
            tree_length,
            overlay,
        }
    }

    fn base_read(
        &self,
        offset: u64,
        length: u64,
        overlay: &DataOverlayReadSnapshot,
    ) -> Result<Vec<u8>, RandomAccessError> {
        let amount = usize::try_from(length).map_err(|_| RandomAccessError::OutOfBounds {
            offset,
            end: offset.checked_add(length),
            length: usize::MAX as u64,
        })?;
        let mut out = vec![0u8; amount];
        if length == 0 {
            return Ok(out);
        }

        let end = offset
            .checked_add(length)
            .ok_or(RandomAccessError::OutOfBounds {
                offset,
                end: None,
                length: overlay.logical_len,
            })?;
        if offset >= overlay.base_len {
            return Ok(out);
        }
        let base_end = end.min(overlay.base_len);
        let dependencies = self
            .dependencies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let tree_length = *self
            .tree_length
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for_each_data_span_lazy(
            self.reader.as_ref(),
            self.data_pointer,
            &dependencies,
            &self.tree,
            tree_length,
            offset,
            base_end,
            |index, block_start, block_size| {
                let block_end = block_start
                    .checked_add(block_size)
                    .ok_or_else(|| random_access_error(overflow("data block end")))?;
                if overlay.covers(block_start, block_end) {
                    return Ok(());
                }
                let data_pointer = find_block_dependency(&dependencies, index)
                    .map_or(self.data_pointer, |dependency| dependency.data_pointer);
                let Some(block) = self
                    .reader
                    .get(&key_block(data_pointer, index))
                    .map_err(random_access_error)?
                else {
                    return Ok(());
                };
                if block.len() as u64 != block_size {
                    return Err(RandomAccessError::IO {
                        return_code: None,
                        context: Some(format!(
                            "Corestore block {index} has {} bytes, expected {block_size}",
                            block.len(),
                        )),
                        source: std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "Corestore block size mismatch",
                        ),
                    });
                }
                let start = offset.max(block_start);
                let stop = base_end.min(block_end);
                if start < stop {
                    let dst = (start - offset) as usize;
                    let src = (start - block_start) as usize;
                    let count = (stop - start) as usize;
                    out[dst..dst + count].copy_from_slice(&block[src..src + count]);
                }
                Ok(())
            },
        )?;
        Ok(out)
    }
}

#[async_trait]
impl RandomAccess for CorestoreDataView {
    async fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), RandomAccessError> {
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(RandomAccessError::OutOfBounds {
                offset,
                end: None,
                length: self
                    .overlay
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .len,
            })?;
        let mut overlay = self
            .overlay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        overlay.push(DataPatch::Write {
            offset,
            data: Arc::from(data),
        });
        overlay.len = overlay.len.max(end);
        Ok(())
    }

    async fn read(&mut self, offset: u64, length: u64) -> Result<Vec<u8>, RandomAccessError> {
        let overlay = lock_unpoison(&self.overlay);
        let end = offset
            .checked_add(length)
            .ok_or(RandomAccessError::OutOfBounds {
                offset,
                end: None,
                length: overlay.len,
            })?;
        if end > overlay.len {
            return Err(RandomAccessError::OutOfBounds {
                offset,
                end: Some(end),
                length: overlay.len,
            });
        }
        let snapshot = overlay.read_snapshot(offset, end)?;
        drop(overlay);

        let mut out = self.base_read(offset, length, &snapshot)?;
        snapshot.apply(offset, &mut out);
        Ok(out)
    }

    async fn del(&mut self, offset: u64, length: u64) -> Result<(), RandomAccessError> {
        let mut overlay = self
            .overlay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let end = offset
            .checked_add(length)
            .ok_or(RandomAccessError::OutOfBounds {
                offset,
                end: None,
                length: overlay.len,
            })?;
        if end > overlay.len {
            return Err(RandomAccessError::OutOfBounds {
                offset,
                end: Some(end),
                length: overlay.len,
            });
        }
        if length != 0 {
            overlay.push(DataPatch::Zero { start: offset, end });
        }
        if end >= overlay.len {
            overlay.len = offset;
        }
        Ok(())
    }

    async fn truncate(&mut self, length: u64) -> Result<(), RandomAccessError> {
        let mut overlay = self
            .overlay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let old_len = overlay.len;
        if length != old_len {
            overlay.push(DataPatch::Zero {
                start: length.min(old_len),
                end: length.max(old_len),
            });
            overlay.len = length;
        }
        Ok(())
    }

    async fn len(&mut self) -> Result<u64, RandomAccessError> {
        Ok(self
            .overlay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len)
    }

    async fn is_empty(&mut self) -> Result<bool, RandomAccessError> {
        Ok(self
            .overlay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len
            == 0)
    }

    async fn sync_all(&mut self) -> Result<(), RandomAccessError> {
        Ok(())
    }
}

fn data_overlay_read_error(context: &str) -> RandomAccessError {
    RandomAccessError::IO {
        return_code: None,
        context: Some(format!("Corestore Data overlay is inconsistent: {context}")),
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, context),
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "map_err adapters receive and consume owned error values"
)]
fn random_access_error(error: HypercoreError) -> RandomAccessError {
    RandomAccessError::IO {
        return_code: None,
        context: Some("Corestore lazy Data read failed".into()),
        source: std::io::Error::other(error.to_string()),
    }
}

fn effective_tree_meta(
    reader: &dyn CorestoreReader,
    data_pointer: u64,
    dependencies: &[DependencyRecord],
    cache: &CorestoreTreeView,
    index: u64,
) -> Result<Option<TreeMeta>, HypercoreError> {
    if let Some(node) = lock_unpoison(cache).get(&index).copied() {
        return Ok(Some(node));
    }
    let pointer = find_tree_dependency(dependencies, index)
        .map_or(data_pointer, |dependency| dependency.data_pointer);
    let storage_key = key_tree(pointer, index);
    let shared_generation = cache.shared.as_ref().map(|shared| shared.generation());
    if let (Some(shared), Some(generation)) = (cache.shared.as_ref(), shared_generation)
        && let Some(node) = shared.get(&storage_key, generation)
    {
        return Ok(Some(node));
    }
    let Some(raw) = reader.get(&storage_key)? else {
        return Ok(None);
    };
    let (encoded_index, node) = decode_tree_node(&raw)?;
    if encoded_index != index {
        return Err(HypercoreError::CorruptStorage {
            store: Store::Tree,
            context: Some("Corestore tree key/value index mismatch".into()),
        });
    }
    if let (Some(shared), Some(generation)) = (cache.shared.as_ref(), shared_generation) {
        shared.insert(storage_key, node, generation);
    }
    Ok(Some(node))
}

fn tree_node_size_lazy(
    reader: &dyn CorestoreReader,
    data_pointer: u64,
    dependencies: &[DependencyRecord],
    cache: &CorestoreTreeView,
    index: u64,
) -> Result<u64, HypercoreError> {
    if let Some(node) = effective_tree_meta(reader, data_pointer, dependencies, cache, index)? {
        return Ok(node.size);
    }
    if index & 1 == 0 {
        return Err(HypercoreError::CorruptStorage {
            store: Store::Tree,
            context: Some(format!("Missing leaf size for Corestore tree node {index}")),
        });
    }
    let left = flat_tree::left_child(index).ok_or_else(|| HypercoreError::CorruptStorage {
        store: Store::Tree,
        context: Some(format!(
            "Corestore internal tree node {index} has no left child"
        )),
    })?;
    let right = flat_tree::right_child(index).ok_or_else(|| HypercoreError::CorruptStorage {
        store: Store::Tree,
        context: Some(format!(
            "Corestore internal tree node {index} has no right child"
        )),
    })?;
    tree_node_size_lazy(reader, data_pointer, dependencies, cache, left)?
        .checked_add(tree_node_size_lazy(
            reader,
            data_pointer,
            dependencies,
            cache,
            right,
        )?)
        .ok_or_else(|| overflow("tree size"))
}

fn for_each_full_root(
    block_count: u64,
    mut visitor: impl FnMut(u64) -> Result<(), HypercoreError>,
) -> Result<(), HypercoreError> {
    block_count
        .checked_mul(2)
        .ok_or_else(|| overflow("tree index"))?;
    let mut remaining = block_count;
    let mut leaf_offset = 0u64;
    while remaining != 0 {
        let span = 1u64 << (u64::BITS - 1 - remaining.leading_zeros());
        let root = leaf_offset
            .checked_mul(2)
            .and_then(|offset| offset.checked_add(span - 1))
            .ok_or_else(|| overflow("tree root"))?;
        visitor(root)?;
        leaf_offset = leaf_offset
            .checked_add(span)
            .ok_or_else(|| overflow("tree leaf offset"))?;
        remaining -= span;
    }
    Ok(())
}

fn tree_prefix_byte_length_lazy(
    reader: &dyn CorestoreReader,
    data_pointer: u64,
    dependencies: &[DependencyRecord],
    cache: &CorestoreTreeView,
    block_index: u64,
) -> Result<u64, HypercoreError> {
    // `full_roots(block_index * 2)` is just the descending set bits of the
    // leaf count. Walk those complete subtrees directly instead of allocating
    // a temporary root vector for every prefix query.
    let mut sum = 0u64;
    for_each_full_root(block_index, |root| {
        sum = sum
            .checked_add(tree_node_size_lazy(
                reader,
                data_pointer,
                dependencies,
                cache,
                root,
            )?)
            .ok_or_else(|| overflow("byte length"))?;
        Ok(())
    })?;
    Ok(sum)
}

fn tree_block_span_for_offset_lazy(
    reader: &dyn CorestoreReader,
    data_pointer: u64,
    dependencies: &[DependencyRecord],
    cache: &CorestoreTreeView,
    tree_length: u64,
    offset: u64,
) -> Result<Option<(u64, u64, u64)>, HypercoreError> {
    if tree_length == 0 {
        return Ok(None);
    }

    // Full flat-tree roots cover consecutive power-of-two leaf spans. Find the
    // one containing `offset`, then descend by subtree byte size. The previous
    // implementation binary-searched block numbers and recomputed a complete
    // Merkle prefix at every midpoint, making one seek O(log n * popcount(n))
    // tree lookups. This is O(popcount(n) + log n) and carries the byte prefix
    // forward instead of rebuilding it.
    let mut remaining = tree_length;
    let mut leaf_offset = 0u64;
    let mut byte_offset = 0u64;
    while remaining != 0 {
        let span = 1u64 << (u64::BITS - 1 - remaining.leading_zeros());
        let root = leaf_offset
            .checked_mul(2)
            .and_then(|base| base.checked_add(span - 1))
            .ok_or_else(|| overflow("tree root"))?;
        let root_size = tree_node_size_lazy(reader, data_pointer, dependencies, cache, root)?;
        let root_end = byte_offset
            .checked_add(root_size)
            .ok_or_else(|| overflow("tree byte offset"))?;

        if offset < root_end {
            let mut node = root;
            let mut node_span = span;
            let mut block_index = leaf_offset;
            while node_span > 1 {
                let half = node_span / 2;
                let left = node
                    .checked_sub(half)
                    .ok_or_else(|| overflow("tree left child"))?;
                let left_size =
                    tree_node_size_lazy(reader, data_pointer, dependencies, cache, left)?;
                let left_end = byte_offset
                    .checked_add(left_size)
                    .ok_or_else(|| overflow("tree byte offset"))?;
                if offset < left_end {
                    node = left;
                } else {
                    byte_offset = left_end;
                    node = node
                        .checked_add(half)
                        .ok_or_else(|| overflow("tree right child"))?;
                    block_index = block_index
                        .checked_add(half)
                        .ok_or_else(|| overflow("block index"))?;
                }
                node_span = half;
            }

            let size = tree_node_size_lazy(reader, data_pointer, dependencies, cache, node)?;
            let block_end = byte_offset
                .checked_add(size)
                .ok_or_else(|| overflow("tree block end"))?;
            return Ok(
                (size != 0 && offset >= byte_offset && offset < block_end).then_some((
                    block_index,
                    byte_offset,
                    size,
                )),
            );
        }

        byte_offset = root_end;
        leaf_offset = leaf_offset
            .checked_add(span)
            .ok_or_else(|| overflow("tree leaf offset"))?;
        remaining -= span;
    }
    Ok(None)
}

#[expect(
    clippy::too_many_arguments,
    reason = "hot lazy-data traversal keeps scalar state explicit and allocation-free"
)]
fn for_each_data_span_lazy(
    reader: &dyn CorestoreReader,
    data_pointer: u64,
    dependencies: &[DependencyRecord],
    cache: &CorestoreTreeView,
    tree_length: u64,
    start: u64,
    end: u64,
    mut visitor: impl FnMut(u64, u64, u64) -> Result<(), RandomAccessError>,
) -> Result<(), RandomAccessError> {
    if start >= end {
        return Ok(());
    }
    let Some((mut index, mut block_start, mut size)) = tree_block_span_for_offset_lazy(
        reader,
        data_pointer,
        dependencies,
        cache,
        tree_length,
        start,
    )
    .map_err(random_access_error)?
    else {
        return Ok(());
    };

    while index < tree_length && block_start < end {
        let block_end = block_start
            .checked_add(size)
            .ok_or_else(|| random_access_error(overflow("data span end")))?;
        if size != 0 && block_end > start {
            visitor(index, block_start, size)?;
        }
        index = index
            .checked_add(1)
            .ok_or_else(|| random_access_error(overflow("block index")))?;
        block_start = block_end;
        if index < tree_length && block_start < end {
            size = tree_node_size_lazy(reader, data_pointer, dependencies, cache, index * 2)
                .map_err(random_access_error)?;
        }
    }
    Ok(())
}

fn absolute_path(path: &Path) -> Result<PathBuf, HypercoreError> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    Ok(std::env::current_dir()?.join(path))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "map_err adapters receive and consume owned RocksDB errors"
)]
fn rocks_error(error: rocksdb::Error) -> HypercoreError {
    HypercoreError::IO {
        context: Some("RocksDB/Corestore operation failed".into()),
        source: std::io::Error::other(error.to_string()),
    }
}

fn rocksdb_background_work(db: &DB, pause: bool) -> Result<(), HypercoreError> {
    let result = if pause {
        rocksdb_background::pause(db)
    } else {
        rocksdb_background::resume(db)
    };
    result.map_err(|message| HypercoreError::IO {
        context: Some("RocksDB/Corestore background-work transition failed".into()),
        source: std::io::Error::other(message),
    })
}

#[derive(Debug, Clone, Default)]
struct StoreHead {
    version: u64,
    cores: u64,
    datas: u64,
    groups: u64,
    seed: Option<[u8; 32]>,
    default_discovery_key: Option<[u8; 32]>,
}

#[derive(Debug, Clone)]
struct CoreRecord {
    version: u64,
    core_pointer: u64,
    data_pointer: u64,
    alias: Option<CoreAlias>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CoreAlias {
    name: String,
    namespace: [u8; 32],
}

#[derive(Debug, Clone)]
struct CoreBinding {
    discovery_key: [u8; 32],
    core_pointer: u64,
    data_pointer: u64,
    default_data_pointer: u64,
    dependencies: Vec<DependencyRecord>,
}

impl CoreBinding {
    fn is_default(&self) -> bool {
        self.data_pointer == self.default_data_pointer
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionRecord {
    name: String,
    data_pointer: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DependencyRecord {
    data_pointer: u64,
    length: u64,
}

#[derive(Debug, Clone)]
struct AuthRecord {
    key: [u8; 32],
    discovery_key: [u8; 32],
    manifest: Option<Manifest>,
    key_pair: Option<PartialKeypair>,
    encryption_key: Option<Vec<u8>>,
}

impl From<AuthRecord> for CorestoreAuth {
    fn from(value: AuthRecord) -> Self {
        Self {
            key: value.key,
            discovery_key: value.discovery_key,
            manifest: value.manifest,
            key_pair: value.key_pair,
            encryption_key: value.encryption_key,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct HeadRecord {
    fork: u64,
    length: u64,
    root_hash: [u8; 32],
    signature: Option<Vec<u8>>,
    timestamp: u64,
}

impl From<HeadRecord> for CorestoreHead {
    fn from(value: HeadRecord) -> Self {
        Self {
            fork: value.fork,
            length: value.length,
            root_hash: value.root_hash,
            signature: value.signature,
            timestamp: value.timestamp,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct HintsRecord {
    contiguous_length: u64,
    remote_contiguous_length: u64,
    recovering: u64,
}

impl From<HintsRecord> for CorestoreHints {
    fn from(value: HintsRecord) -> Self {
        Self {
            contiguous_length: value.contiguous_length,
            remote_contiguous_length: value.remote_contiguous_length,
            recovering: value.recovering,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct TreeMeta {
    size: u64,
    hash: [u8; 32],
}

#[derive(Debug, Default)]
struct CorestoreTreeCacheState {
    latest: HashMap<Vec<u8>, TreeMeta>,
    oldest: HashMap<Vec<u8>, TreeMeta>,
    gced: bool,
}

#[derive(Debug)]
struct CorestoreTreeCache {
    max_size: usize,
    max_age_ms: u64,
    generation: AtomicU64,
    state: StdMutex<CorestoreTreeCacheState>,
    gc_stop: StdMutex<Option<mpsc::Sender<()>>>,
    gc_worker: StdMutex<Option<JoinHandle<()>>>,
}

struct CorestoreTreeCacheWriteGuard<'a> {
    cache: &'a CorestoreTreeCache,
}

impl Drop for CorestoreTreeCacheWriteGuard<'_> {
    fn drop(&mut self) {
        // Odd generations bypass the cache. Publish the post-write even generation
        // only after the writer has invalidated every touched physical key.
        self.cache.generation.fetch_add(1, Ordering::Release);
    }
}

impl CorestoreTreeCache {
    fn new(max_size: usize, max_age_ms: u64) -> Arc<Self> {
        let cache = Arc::new(Self {
            max_size,
            max_age_ms,
            generation: AtomicU64::new(0),
            state: StdMutex::new(CorestoreTreeCacheState::default()),
            gc_stop: StdMutex::new(None),
            gc_worker: StdMutex::new(None),
        });

        // Xache 1.2.1 rotates two generations every ceil(2/3 * maxAge) ms.
        // It intentionally does not track exact per-entry deadlines.
        if max_age_ms > 0 {
            // ceil(2 * maxAge / 3), written without multiplication overflow.
            let tick_ms = (max_age_ms / 3) * 2
                + match max_age_ms % 3 {
                    0 => 0,
                    1 => 1,
                    _ => 2,
                };
            let (stop_tx, stop_rx) = mpsc::channel();
            let weak = Arc::downgrade(&cache);
            match std::thread::Builder::new()
                .name("corestore-tree-cache-gc".into())
                .spawn(move || {
                    loop {
                        match stop_rx.recv_timeout(Duration::from_millis(tick_ms.max(1))) {
                            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                let Some(cache) = weak.upgrade() else {
                                    break;
                                };
                                cache.gc_auto();
                            }
                        }
                    }
                }) {
                Ok(worker) => {
                    *lock_unpoison(&cache.gc_stop) = Some(stop_tx);
                    *lock_unpoison(&cache.gc_worker) = Some(worker);
                }
                Err(error) => {
                    tracing::warn!(%error, "failed to start Corestore tree-cache GC worker; max-age rotation disabled");
                }
            }
        }

        cache
    }

    fn max_size(&self) -> usize {
        self.max_size
    }

    fn max_age_ms(&self) -> u64 {
        self.max_age_ms
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn begin_write(&self) -> CorestoreTreeCacheWriteGuard<'_> {
        // Serialize the generation transition with cache lookup/insert critical
        // sections. Without this lock, a reader could pass its second generation
        // check and return a stale node just after a writer flipped the generation
        // odd. Taking the same state lock makes the transition linearizable.
        let _state = lock_unpoison(&self.state);
        let previous = self.generation.fetch_add(1, Ordering::AcqRel);
        debug_assert_eq!(previous & 1, 0, "Corestore writes must be serialized");
        CorestoreTreeCacheWriteGuard { cache: self }
    }

    fn get(&self, key: &[u8], generation: u64) -> Option<TreeMeta> {
        if generation & 1 != 0 || self.generation() != generation {
            return None;
        }
        let mut state = lock_unpoison(&self.state);
        if self.generation() != generation {
            return None;
        }
        if let Some(node) = state.latest.get(key).copied() {
            return Some(node);
        }
        if let Some(node) = state.oldest.remove(key) {
            state.latest.insert(key.to_vec(), node);
            return Some(node);
        }
        None
    }

    fn insert(&self, key: Vec<u8>, node: TreeMeta, generation: u64) {
        if generation & 1 != 0 || self.generation() != generation {
            return;
        }
        let mut state = lock_unpoison(&self.state);
        if self.generation() != generation {
            return;
        }
        state.oldest.remove(&key);
        state.latest.insert(key, node);
        if state.latest.len() >= self.max_size {
            Self::gc_locked(&mut state);
        }
    }

    fn gc_locked(state: &mut CorestoreTreeCacheState) {
        state.gced = true;
        state.oldest = std::mem::take(&mut state.latest);
    }

    fn gc_auto(&self) {
        let mut state = lock_unpoison(&self.state);
        if !state.gced {
            Self::gc_locked(&mut state);
        }
        state.gced = false;
    }

    fn clear(&self) {
        let mut state = lock_unpoison(&self.state);
        state.gced = true;
        state.latest.clear();
        state.oldest.clear();
    }

    fn destroy(&self) {
        self.clear();
        if let Some(stop) = lock_unpoison(&self.gc_stop).take() {
            let _ = stop.send(());
        }
        if let Some(worker) = lock_unpoison(&self.gc_worker).take() {
            let _ = worker.join();
        }
    }

    fn invalidate_key(&self, key: &[u8]) {
        let mut state = lock_unpoison(&self.state);
        state.latest.remove(key);
        state.oldest.remove(key);
    }

    fn invalidate_range(&self, start: &[u8], end: &[u8]) {
        let mut state = lock_unpoison(&self.state);
        state
            .latest
            .retain(|key, _| !(start <= key.as_slice() && key.as_slice() < end));
        state
            .oldest
            .retain(|key, _| !(start <= key.as_slice() && key.as_slice() < end));
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        let state = lock_unpoison(&self.state);
        state.latest.len() + state.oldest.len()
    }
}

#[derive(Debug, Clone)]
struct CorestoreTreeView {
    local: Arc<StdMutex<BTreeMap<u64, TreeMeta>>>,
    shared: Option<Arc<CorestoreTreeCache>>,
}

impl CorestoreTreeView {
    fn new(shared: Option<Arc<CorestoreTreeCache>>) -> Self {
        Self {
            local: Arc::new(StdMutex::new(BTreeMap::new())),
            shared,
        }
    }
}

impl Deref for CorestoreTreeView {
    type Target = StdMutex<BTreeMap<u64, TreeMeta>>;

    fn deref(&self) -> &Self::Target {
        self.local.as_ref()
    }
}

#[derive(Debug, Clone)]
struct GroupRecord {
    key: Option<[u8; 32]>,
    pointer: u64,
}

/// Per-core logical Corestore state plus transient codec-facing caches.
#[derive(Debug)]
pub(crate) struct CorestoreRuntime {
    db: Arc<CorestoreDb>,
    reader: Arc<dyn CorestoreReader>,
    snapshotted: bool,
    binding: Option<CoreBinding>,
    tree: CorestoreTreeView,
    tree_length: Arc<StdMutex<u64>>,
    dependencies: Arc<StdMutex<Arc<[DependencyRecord]>>>,
    data_overlay: Option<Arc<StdMutex<DataOverlay>>>,
    user_data: Arc<HashMap<String, Arc<[u8]>>>,
    group: Option<GroupRecord>,
    group_key: Option<[u8; 32]>,
    head_timestamp: u64,
    pending: Vec<StoreInfo>,
    pending_blocks: Vec<PendingBlockOp>,
    transaction: Option<CorestoreTransaction>,
    atom_view: Option<Arc<CorestoreOverlayReader>>,
    atom_owner: Option<u64>,
}

pub(crate) async fn open_storage(
    handle: &CorestoreHandle,
    discovery_key: Option<[u8; 32]>,
) -> Result<Storage, HypercoreError> {
    open_runtime_storage(CorestoreRuntime::new(handle.inner.clone(), discovery_key)?).await
}

async fn open_runtime_storage(mut runtime: CorestoreRuntime) -> Result<Storage, HypercoreError> {
    let mut storage = Storage::new_memory().await?;
    if runtime.binding.is_some() {
        runtime.materialize(&mut storage).await?;
    }
    storage.corestore = Some(runtime);
    Ok(storage)
}

impl CorestoreRuntime {
    pub(crate) fn read_only(&self) -> bool {
        self.db.read_only
    }

    pub(crate) fn audit_core_data(
        &self,
        options: CorestoreDataAuditOptions,
    ) -> Result<Option<CorestoreDataAuditStats>, HypercoreError> {
        let binding = self
            .binding
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Corestore audit requires an opened core binding".into(),
            })?;
        CorestoreHandle {
            inner: self.db.clone(),
        }
        .audit_core_data(binding.discovery_key, options)
    }

    /// Forget tree metadata that a destructive physical audit removed.
    ///
    /// Audit writes bypass this runtime's lazy metadata cache. Keep the authenticated
    /// roots/tree shape intact, but ensure subsequent sparse lookups cannot return a
    /// node that no longer exists in Corestore.
    pub(crate) fn reconcile_audit_tree_ranges(&self, ranges: &[(u64, u64)]) {
        if ranges.is_empty() {
            return;
        }
        lock_unpoison(&self.tree).retain(|index, _| {
            !ranges
                .iter()
                .any(|(start, end)| *start <= *index && *index < *end)
        });
    }

    pub(crate) fn has_binding(&self) -> bool {
        self.binding.is_some()
    }

    fn from_binding(
        db: Arc<CorestoreDb>,
        reader: Arc<dyn CorestoreReader>,
        binding: CoreBinding,
        snapshotted: bool,
        use_shared_tree_cache: bool,
    ) -> Result<Self, HypercoreError> {
        let group = read_group(reader.as_ref(), &binding)?;
        let head = read_head(reader.as_ref(), &binding)?.unwrap_or_default();
        let head_timestamp = head.timestamp;
        let tree_length = head.length;
        let dependencies = binding.dependencies.clone();
        let shared_tree_cache = use_shared_tree_cache.then(|| db.tree_cache.clone());
        Ok(Self {
            db,
            reader,
            snapshotted,
            binding: Some(binding),
            tree: CorestoreTreeView::new(shared_tree_cache),
            tree_length: Arc::new(StdMutex::new(tree_length)),
            dependencies: Arc::new(StdMutex::new(Arc::from(dependencies))),
            data_overlay: None,
            user_data: Arc::new(HashMap::new()),
            group_key: group.as_ref().and_then(|group| group.key),
            group,
            head_timestamp,
            pending: Vec::new(),
            pending_blocks: Vec::new(),
            transaction: None,
            atom_view: None,
            atom_owner: None,
        })
    }

    fn new(db: Arc<CorestoreDb>, requested: Option<[u8; 32]>) -> Result<Self, HypercoreError> {
        // `None` deliberately means a fresh/unbound core. Callers that want to
        // reopen an existing core should pass its discovery key. This is needed
        // to create a second core in a non-empty Corestore.
        let selected = requested;
        let binding = selected
            .map(|key| lookup_core(&db, key))
            .transpose()?
            .flatten();
        if let Some(key) = selected
            && binding.is_none()
        {
            return Err(HypercoreError::InvalidOperation {
                context: format!("Corestore has no core for discovery key {}", hex_key(&key)),
            });
        }
        if let Some(binding) = binding {
            return Self::from_binding(db.clone(), db, binding, false, true);
        }
        let shared_tree_cache = db.tree_cache.clone();
        Ok(Self {
            reader: db.clone(),
            db,
            snapshotted: false,
            binding: None,
            tree: CorestoreTreeView::new(Some(shared_tree_cache)),
            tree_length: Arc::new(StdMutex::new(0)),
            dependencies: Arc::new(StdMutex::new(Arc::from(Vec::<DependencyRecord>::new()))),
            data_overlay: None,
            user_data: Arc::new(HashMap::new()),
            group: None,
            group_key: None,
            head_timestamp: 0,
            pending: Vec::new(),
            pending_blocks: Vec::new(),
            transaction: None,
            atom_view: None,
            atom_owner: None,
        })
    }

    pub(crate) fn staticify_source(&self) -> Result<CorestoreStaticifySource, HypercoreError> {
        let binding = self
            .binding
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Staticify requires an opened Corestore binding".into(),
            })?;
        let auth = read_auth(self.reader.as_ref(), binding)?;
        if auth.manifest.is_none() {
            return Err(HypercoreError::InvalidOperation {
                context: "Staticify requires source manifest authentication".into(),
            });
        }
        let head =
            read_head(self.reader.as_ref(), binding)?.map(|head| (head.length, head.root_hash));
        Ok((binding.core_pointer, binding.data_pointer, head))
    }

    pub(crate) fn database_identity(&self) -> usize {
        Arc::as_ptr(&self.db) as usize
    }

    pub(crate) fn create_atom(&self) -> Result<CorestoreAtom, HypercoreError> {
        if self.snapshotted {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot atomize a Corestore snapshot".into(),
            });
        }
        Ok(CorestoreAtom {
            db: self.db.clone(),
            view: CorestoreOverlayReader::new(self.db.clone()),
        })
    }

    pub(crate) async fn atomize(&self, atom: &CorestoreAtom) -> Result<Storage, HypercoreError> {
        if self.snapshotted {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot atomize a Corestore snapshot".into(),
            });
        }
        if !Arc::ptr_eq(&self.db, &atom.db) {
            return Err(HypercoreError::InvalidOperation {
                context: "Corestore atom belongs to a different database".into(),
            });
        }
        let binding = self
            .binding
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Cannot atomize an uninitialized Corestore core".into(),
            })?
            .clone();
        let owner = atom.view.allocate_owner();
        let mut runtime =
            Self::from_binding(self.db.clone(), atom.view.clone(), binding, false, false)?;
        runtime.atom_view = Some(atom.view.clone());
        runtime.atom_owner = Some(owner);
        let mut storage = open_runtime_storage(runtime).await?;
        storage.begin_transaction()?;
        Ok(storage)
    }

    pub(crate) fn dependency_length(&self) -> Option<u64> {
        self.binding
            .as_ref()?
            .dependencies
            .last()
            .map(|dependency| dependency.length)
    }

    pub(crate) fn bitfield_page_provider(
        &self,
        mark: bool,
    ) -> Option<Arc<dyn BitfieldPageProvider>> {
        let binding = self.binding.as_ref()?;
        Some(Arc::new(CorestoreBitfieldProvider {
            reader: self.reader.clone(),
            // Hypercore owns one availability/mark bitfield on the default
            // SessionState. Named-session suffix blocks are read directly
            // from their keyed block namespace before that bitfield is used.
            data_pointer: binding.default_data_pointer,
            mark,
        }))
    }

    fn refresh_atom_transaction_view(&self) {
        let (Some(view), Some(owner), Some(transaction)) =
            (&self.atom_view, self.atom_owner, self.transaction.as_ref())
        else {
            return;
        };
        let staged = transaction
            .staged
            .as_ref()
            .map_or_else(CorestoreBatch::default, |staged| staged.batch.clone());
        view.replace_staged(owner, staged);
    }

    pub(crate) fn stage_block_put(
        &mut self,
        index: u64,
        value: &[u8],
    ) -> Result<(), HypercoreError> {
        if self.snapshotted {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot write through a Corestore snapshot".into(),
            });
        }
        if self.transaction.is_some() {
            let binding =
                self.binding
                    .as_ref()
                    .ok_or_else(|| {
                        HypercoreError::InvalidOperation {
                    context:
                        "Cannot stage a transactional Corestore block before core initialization"
                            .into(),
                }
                    })?;
            return self.push_transaction_direct_op(CorestoreOp::Put(
                Arc::from(key_block(binding.data_pointer, index)),
                Arc::from(value),
            ));
        }
        self.pending_blocks
            .push(PendingBlockOp::Put(index, value.to_vec()));
        Ok(())
    }

    pub(crate) fn stage_block_put_owned(
        &mut self,
        index: u64,
        value: Vec<u8>,
    ) -> Result<(), HypercoreError> {
        if self.snapshotted {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot write through a Corestore snapshot".into(),
            });
        }
        if self.transaction.is_some() {
            let binding =
                self.binding
                    .as_ref()
                    .ok_or_else(|| {
                        HypercoreError::InvalidOperation {
                    context:
                        "Cannot stage a transactional Corestore block before core initialization"
                            .into(),
                }
                    })?;
            return self.push_transaction_direct_op(CorestoreOp::Put(
                Arc::from(key_block(binding.data_pointer, index)),
                Arc::from(value),
            ));
        }
        self.pending_blocks.push(PendingBlockOp::Put(index, value));
        Ok(())
    }

    pub(crate) fn stage_block_delete_range(
        &mut self,
        start: u64,
        end: Option<u64>,
    ) -> Result<(), HypercoreError> {
        if self.snapshotted {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot write through a Corestore snapshot".into(),
            });
        }
        if self.transaction.is_some() {
            let binding =
                self.binding
                    .as_ref()
                    .ok_or_else(|| {
                        HypercoreError::InvalidOperation {
                    context:
                        "Cannot stage a transactional Corestore block before core initialization"
                            .into(),
                }
                    })?;
            return self.push_transaction_direct_op(CorestoreOp::DeleteRange(
                Arc::from(key_block(binding.data_pointer, start)),
                Arc::from(end.map_or_else(
                    || key_block_infinity(binding.data_pointer),
                    |end| key_block(binding.data_pointer, end),
                )),
            ));
        }
        self.pending_blocks
            .push(PendingBlockOp::DeleteRange(start, end));
        Ok(())
    }

    fn push_transaction_direct_op(&mut self, op: CorestoreOp) -> Result<(), HypercoreError> {
        if self.transaction.is_none() {
            return Err(HypercoreError::InvalidOperation {
                context: "No Corestore storage transaction is active".into(),
            });
        }
        if let (Some(view), Some(owner)) = (&self.atom_view, self.atom_owner) {
            view.append_op(owner, op.clone());
        }
        let transaction =
            self.transaction
                .as_mut()
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "No Corestore storage transaction is active".into(),
                })?;
        Arc::make_mut(&mut transaction.direct.ops).push(op);
        Ok(())
    }

    pub(crate) fn get_block(&self, index: u64) -> Result<Option<Vec<u8>>, HypercoreError> {
        let binding = self
            .binding
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Cannot read Corestore block data before core initialization".into(),
            })?;
        let data_pointer = find_block_dependency(&binding.dependencies, index)
            .map_or(binding.data_pointer, |dependency| dependency.data_pointer);
        self.reader.get(&key_block(data_pointer, index))
    }

    pub(crate) fn get_user_data(&self, name: &str) -> Result<Option<Vec<u8>>, HypercoreError> {
        let binding = self
            .binding
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Cannot read Corestore user data before core initialization".into(),
            })?;
        self.reader.get(&key_user_data(binding.data_pointer, name))
    }

    pub(crate) fn user_data_entries(&self) -> Result<Vec<(String, Vec<u8>)>, HypercoreError> {
        let binding = self
            .binding
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Cannot enumerate Corestore user data before core initialization".into(),
            })?;
        read_user_data(self.reader.as_ref(), binding.data_pointer)
    }

    pub(crate) fn user_data_keys(&self) -> Result<Vec<String>, HypercoreError> {
        let mut keys = Vec::new();
        self.for_each_user_data(&mut |key, _| {
            keys.push(key.to_owned());
            Ok(())
        })?;
        Ok(keys)
    }

    pub(crate) fn for_each_user_data(
        &self,
        visitor: &mut CorestoreUserDataVisitor<'_>,
    ) -> Result<(), HypercoreError> {
        let binding = self
            .binding
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Cannot enumerate Corestore user data before core initialization".into(),
            })?;
        let prefix = key_user_data_prefix(binding.data_pointer);
        self.reader.for_each_prefix(&prefix, &mut |key, value| {
            let name = decode_index_string_tail(key, prefix.len())?;
            visitor(&name, value)
        })
    }

    pub(crate) fn set_user_data(
        &mut self,
        name: &str,
        value: Option<&[u8]>,
    ) -> Result<(), HypercoreError> {
        let binding = self
            .binding
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Cannot write Corestore user data before core initialization".into(),
            })?;
        let key = key_user_data(binding.data_pointer, name);
        let mut batch = CorestoreBatch::default();
        match value {
            Some(value) => Arc::make_mut(&mut batch.ops)
                .push(CorestoreOp::Put(Arc::from(key), Arc::from(value))),
            None => Arc::make_mut(&mut batch.ops).push(CorestoreOp::Delete(Arc::from(key))),
        }
        self.apply_direct_batch(batch)
    }

    pub(crate) fn clear_user_data(&mut self) -> Result<(), HypercoreError> {
        let binding = self
            .binding
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Cannot clear Corestore user data before core initialization".into(),
            })?;
        let prefix = key_user_data_prefix(binding.data_pointer);
        // DATA_USER_DATA is followed by DATA_LOCAL in the schema, so use the
        // next subspace as the exclusive end exactly like the JS range key.
        let end = key_parts(&[TL_DATA, binding.data_pointer, DATA_LOCAL]);
        let mut batch = CorestoreBatch::default();
        Arc::make_mut(&mut batch.ops)
            .push(CorestoreOp::DeleteRange(Arc::from(prefix), Arc::from(end)));
        self.apply_direct_batch(batch)
    }

    fn apply_direct_batch(&mut self, batch: CorestoreBatch) -> Result<(), HypercoreError> {
        if self.snapshotted {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot write through a Corestore snapshot".into(),
            });
        }
        if let Some(transaction) = self.transaction.as_mut() {
            if let (Some(view), Some(owner)) = (&self.atom_view, self.atom_owner) {
                view.append_cloned(owner, &batch);
            }
            transaction.direct.append_owned(batch);
            return Ok(());
        }
        let _guard = self
            .db
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.db.write(&batch)
    }

    pub(crate) async fn resume_named_session(
        &self,
        name: &str,
    ) -> Result<Option<Storage>, HypercoreError> {
        let parent = self
            .binding
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Cannot resume a named Corestore session before the core is initialized"
                    .into(),
            })?;
        let sessions = self
            .reader
            .get(&key_core_sessions(parent.core_pointer))?
            .map(|raw| decode_sessions(&raw))
            .transpose()?
            .unwrap_or_default();
        let Some(session) = sessions.into_iter().find(|session| session.name == name) else {
            return Ok(None);
        };
        let dependencies = load_dependency_chain(self.reader.as_ref(), session.data_pointer)?;
        let binding = CoreBinding {
            discovery_key: parent.discovery_key,
            core_pointer: parent.core_pointer,
            data_pointer: session.data_pointer,
            default_data_pointer: parent.default_data_pointer,
            dependencies,
        };
        let runtime = Self::from_binding(
            self.db.clone(),
            self.reader.clone(),
            binding,
            self.snapshotted,
            self.tree.shared.is_some(),
        )?;
        Ok(Some(open_runtime_storage(runtime).await?))
    }

    pub(crate) async fn create_named_session(&self, name: &str) -> Result<Storage, HypercoreError> {
        if self.snapshotted {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot create a named session from a Corestore snapshot".into(),
            });
        }
        let parent = self
            .binding
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Cannot create a named Corestore session before the core is initialized"
                    .into(),
            })?;
        let head = read_head(self.reader.as_ref(), parent)?;
        let length = head.as_ref().map_or(0, |head| head.length);
        let mut sessions = self
            .reader
            .get(&key_core_sessions(parent.core_pointer))?
            .map(|raw| decode_sessions(&raw))
            .transpose()?
            .unwrap_or_default();

        let db = self.db.clone();
        let _guard = lock_unpoison(&db.write_lock);
        let cf = db.cf()?;
        let mut batch = CorestoreBatch::default();
        let mut store_head = self.db.read_store_head()?.unwrap_or(StoreHead {
            version: SCHEMA_VERSION,
            ..StoreHead::default()
        });
        if store_head.version != SCHEMA_VERSION {
            return Err(HypercoreError::InvalidOperation {
                context: format!(
                    "Unsupported Corestore schema version {}",
                    store_head.version
                ),
            });
        }

        let (data_pointer, fresh) =
            if let Some(session) = sessions.iter().find(|session| session.name == name) {
                (session.data_pointer, false)
            } else {
                let data_pointer = store_head.datas;
                store_head.datas = advance_index_pointer(store_head.datas, "data pointer")?;
                // HypercoreStorage allocates the data pointer in its own store-head
                // publication before the session record is written. Preserve that
                // crash boundary rather than combining both mutations.
                let mut allocation = CorestoreBatch::default();
                allocation.put_cf(cf, key_store_head(), encode_store_head(&store_head));
                self.db.write(&allocation)?;
                sessions.push(SessionRecord {
                    name: name.to_owned(),
                    data_pointer,
                });
                (data_pointer, true)
            };
        batch.put_cf(
            cf,
            key_core_sessions(parent.core_pointer),
            encode_sessions(&sessions),
        );

        let dependencies = add_dependency(
            &parent.dependencies,
            Some(DependencyRecord {
                data_pointer: parent.data_pointer,
                length,
            }),
        );
        let dependency =
            dependencies
                .last()
                .copied()
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "Named Corestore session has no dependency head".into(),
                })?;
        if let Some(head) = head.as_ref()
            && length != 0
        {
            batch.put_cf(cf, key_head(data_pointer), encode_head(head));
        }
        batch.put_cf(
            cf,
            key_dependency(data_pointer),
            encode_dependency(dependency),
        );
        if !fresh {
            batch.delete_range_cf(
                cf,
                key_block(data_pointer, 0),
                key_block_infinity(data_pointer),
            );
            batch.delete_range_cf(
                cf,
                key_tree(data_pointer, 0),
                key_tree_infinity(data_pointer),
            );
            batch.delete_range_cf(
                cf,
                key_bitfield(data_pointer, 0),
                key_bitfield_infinity(data_pointer),
            );
        }
        self.db.write(&batch)?;
        drop(_guard);

        let binding = CoreBinding {
            discovery_key: parent.discovery_key,
            core_pointer: parent.core_pointer,
            data_pointer,
            default_data_pointer: parent.default_data_pointer,
            dependencies,
        };
        let runtime = Self::from_binding(self.db.clone(), self.db.clone(), binding, false, true)?;
        open_runtime_storage(runtime).await
    }

    pub(crate) fn advance_named_dependency(
        &mut self,
        gc_start: u64,
        length: u64,
    ) -> Result<(), HypercoreError> {
        if self.snapshotted {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot update dependency through a Corestore snapshot".into(),
            });
        }
        let binding = self
            .binding
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Cannot update Corestore dependency before the core is initialized".into(),
            })?
            .clone();
        if binding.is_default() {
            return Ok(());
        }
        let Some(dependency) = binding
            .dependencies
            .iter()
            .rev()
            .find(|dependency| dependency.length <= length)
            .copied()
            .map(|dependency| DependencyRecord {
                data_pointer: dependency.data_pointer,
                length,
            })
        else {
            return Ok(());
        };

        let _guard = self
            .db
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cf = self.db.cf()?;
        let mut batch = CorestoreBatch::default();
        if gc_start < length {
            batch.delete_range_cf(
                cf,
                key_block(binding.data_pointer, gc_start),
                key_block(binding.data_pointer, length),
            );
        }
        batch.put_cf(
            cf,
            key_dependency(binding.data_pointer),
            encode_dependency(dependency),
        );
        self.db.write(&batch)?;

        let dependencies = set_dependency_head(&binding.dependencies, dependency);
        if let Some(binding) = self.binding.as_mut() {
            binding.dependencies = dependencies.clone();
        }
        *self
            .dependencies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::from(dependencies);
        Ok(())
    }

    pub(crate) fn transaction_active(&self) -> bool {
        self.transaction.is_some()
    }

    pub(crate) async fn clone_snapshot(&self) -> Result<Storage, HypercoreError> {
        let binding = self
            .binding
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Cannot snapshot an uninitialized Corestore core".into(),
            })?;
        let physical: Arc<dyn CorestoreReader> = CorestoreSnapshotReader::new(&self.db)?;
        // HypercoreStorage snapshots the logical View as well as the physical
        // RocksDB sequence point. Freeze the current atom/transaction overlay
        // onto the snapshot base so later writes cannot leak in while staged
        // writes remain visible to the snapshot.
        let reader: Arc<dyn CorestoreReader> = if let Some(view) = self.atom_view.as_ref() {
            view.frozen(physical)
        } else if let Some(staged) = self
            .transaction
            .as_ref()
            .and_then(|transaction| transaction.staged.as_ref())
        {
            let frozen = CorestoreOverlayReader::new(physical);
            frozen.replace(1, staged.batch.clone());
            frozen
        } else {
            physical
        };
        let mut storage = Storage::new_memory().await?;
        let mut runtime = Self {
            db: self.db.clone(),
            reader,
            snapshotted: true,
            binding: Some(binding.clone()),
            tree: CorestoreTreeView::new(None),
            tree_length: Arc::new(StdMutex::new(0)),
            dependencies: Arc::new(StdMutex::new(Arc::from(binding.dependencies.clone()))),
            data_overlay: None,
            user_data: Arc::new(HashMap::new()),
            group: None,
            group_key: None,
            head_timestamp: 0,
            pending: Vec::new(),
            pending_blocks: Vec::new(),
            transaction: None,
            atom_view: None,
            atom_owner: None,
        };
        runtime.materialize(&mut storage).await?;
        storage.corestore = Some(runtime);
        Ok(storage)
    }

    pub(crate) fn compact(&self) -> Result<(), HypercoreError> {
        if self.snapshotted {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot compact a Corestore snapshot".into(),
            });
        }
        let Some(binding) = self.binding.as_ref() else {
            return Ok(());
        };
        if self.transaction.is_some() {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot compact a Corestore core while a storage transaction is active"
                    .into(),
            });
        }
        let core_end = binding
            .core_pointer
            .checked_add(1)
            .ok_or_else(|| overflow("core pointer"))?;
        let data_end = binding
            .data_pointer
            .checked_add(1)
            .ok_or_else(|| overflow("data pointer"))?;
        let _guard = self
            .db
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.db.compact_range(
            &key_parts(&[TL_CORE, binding.core_pointer]),
            &key_parts(&[TL_CORE, core_end]),
        )?;
        self.db.compact_range(
            &key_parts(&[TL_DATA, binding.data_pointer]),
            &key_parts(&[TL_DATA, data_end]),
        )?;
        Ok(())
    }

    pub(crate) fn purge(&mut self) -> Result<(), HypercoreError> {
        if self.snapshotted {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot purge a Corestore snapshot".into(),
            });
        }
        let Some(binding) = self.binding.clone() else {
            return Ok(());
        };
        if self.transaction.is_some() {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot purge a Corestore core while a storage transaction is active"
                    .into(),
            });
        }

        let db = self.db.clone();
        let _guard = lock_unpoison(&db.write_lock);
        let cf = db.cf()?;
        let session_data = self
            .db
            .get(&key_core_sessions(binding.core_pointer))?
            .map(|raw| decode_sessions(&raw))
            .transpose()?
            .unwrap_or_default();
        let mut batch = CorestoreBatch::default();
        batch.delete_cf(cf, key_core_by_dkey(&binding.discovery_key));

        let core_end = binding
            .core_pointer
            .checked_add(1)
            .ok_or_else(|| overflow("core pointer"))?;
        batch.delete_range_cf(
            cf,
            key_parts(&[TL_CORE, binding.core_pointer]),
            key_parts(&[TL_CORE, core_end]),
        );

        let mut data_pointers = BTreeSet::new();
        data_pointers.insert(binding.data_pointer);
        data_pointers.extend(session_data.into_iter().map(|session| session.data_pointer));
        for data_pointer in data_pointers {
            let data_end = data_pointer
                .checked_add(1)
                .ok_or_else(|| overflow("data pointer"))?;
            batch.delete_range_cf(
                cf,
                key_parts(&[TL_DATA, data_pointer]),
                key_parts(&[TL_DATA, data_end]),
            );
        }

        if let Some(group) = self.group.as_ref()
            && self.head_timestamp != 0
        {
            batch.delete_cf(
                cf,
                key_group_entry(group.pointer, self.head_timestamp, binding.core_pointer),
            );
        }

        if let Some(mut head) = self.db.read_store_head()?
            && head.default_discovery_key == Some(binding.discovery_key)
        {
            head.default_discovery_key = None;
            batch.put_cf(cf, key_store_head(), encode_store_head(&head));
        }

        self.db.write(&batch)?;
        self.binding = None;
        lock_unpoison(&self.tree).clear();
        self.data_overlay = None;
        self.user_data = Arc::new(HashMap::new());
        self.group = None;
        self.group_key = None;
        self.head_timestamp = 0;
        self.pending.clear();
        self.pending_blocks.clear();
        Ok(())
    }

    pub(crate) fn begin_transaction(&mut self) -> Result<(), HypercoreError> {
        if self.snapshotted {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot write through a Corestore snapshot".into(),
            });
        }
        if self.transaction.is_some() {
            return Err(HypercoreError::InvalidOperation {
                context: "Corestore transaction already active".into(),
            });
        }
        if self.binding.is_none() {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot start a Corestore storage transaction before the core has been initialized".into(),
            });
        }
        self.transaction = Some(CorestoreTransaction {
            tree_undo: BTreeMap::new(),
            group_key_before: self.group_key,
            pending_len: self.pending.len(),
            data_overlay_checkpoint: self.data_overlay.as_ref().map(|overlay| {
                overlay
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .checkpoint()
            }),
            staged: None,
            direct: CorestoreBatch::default(),
        });
        if let (Some(view), Some(owner)) = (&self.atom_view, self.atom_owner) {
            view.remove(owner);
        }
        Ok(())
    }

    pub(crate) fn commit_transaction(&mut self) -> Result<(), HypercoreError> {
        let transaction =
            self.transaction
                .take()
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "No Corestore storage transaction is active".into(),
                })?;

        let staged = transaction.staged.as_ref().map(|staged| &staged.batch);
        let direct = &transaction.direct;
        if staged.is_some_and(|batch| !batch.is_empty()) || !direct.is_empty() {
            let result = {
                let _guard = self
                    .db
                    .write_lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match staged {
                    Some(staged) if !staged.is_empty() && !direct.is_empty() => {
                        self.db.write_batches([staged, direct])
                    }
                    Some(staged) if !staged.is_empty() => self.db.write(staged),
                    _ => self.db.write(direct),
                }
            };
            if let Err(error) = result {
                self.transaction = Some(transaction);
                return Err(error);
            }
        }

        self.transaction = Some(transaction);
        self.finalize_transaction_after_external_commit()
    }

    pub(crate) fn prepared_transaction(&self) -> Option<PreparedCorestoreCommit> {
        let transaction = self.transaction.as_ref()?;
        let staged = transaction
            .staged
            .as_ref()
            .map_or_else(CorestoreBatch::default, |staged| staged.batch.clone());
        let direct = transaction.direct.clone();
        (!staged.is_empty() || !direct.is_empty()).then(|| PreparedCorestoreCommit {
            db: self.db.clone(),
            batches: [staged, direct],
        })
    }

    pub(crate) fn has_prepared_transaction(&self) -> bool {
        self.transaction.as_ref().is_some_and(|transaction| {
            transaction
                .staged
                .as_ref()
                .is_some_and(|staged| !staged.batch.is_empty())
                || !transaction.direct.is_empty()
        })
    }

    pub(crate) fn finalize_transaction_after_external_commit(
        &mut self,
    ) -> Result<(), HypercoreError> {
        let transaction =
            self.transaction
                .take()
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "No Corestore storage transaction is active".into(),
                })?;
        if let Some(staged) = transaction.staged {
            self.apply_staged(staged);
        }
        if let Some(overlay) = &self.data_overlay {
            overlay
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .release_checkpoint();
        }
        if let (Some(view), Some(owner)) = (&self.atom_view, self.atom_owner) {
            view.remove(owner);
        }
        Ok(())
    }

    pub(crate) fn rollback_transaction(&mut self) -> Result<(), HypercoreError> {
        let transaction =
            self.transaction
                .take()
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "No Corestore storage transaction is active".into(),
                })?;
        {
            let mut tree = lock_unpoison(&self.tree);
            for (index, old) in transaction.tree_undo {
                match old {
                    Some(node) => {
                        tree.insert(index, node);
                    }
                    None => {
                        tree.remove(&index);
                    }
                }
            }
        }
        if let (Some(overlay), Some(checkpoint)) =
            (&self.data_overlay, transaction.data_overlay_checkpoint)
        {
            overlay
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .restore(checkpoint);
        }
        self.group_key = transaction.group_key_before;
        self.pending.truncate(transaction.pending_len);
        if let (Some(view), Some(owner)) = (&self.atom_view, self.atom_owner) {
            view.remove(owner);
        }
        self.prune_tree_view();
        Ok(())
    }

    fn remove_tree_view_range(&mut self, start: u64, end: Option<u64>) {
        let mut tree = lock_unpoison(&self.tree);
        let mut transaction = self.transaction.as_mut();
        let mut remember = |index, node| {
            if let Some(transaction) = transaction.as_deref_mut() {
                transaction.tree_undo.entry(index).or_insert(Some(node));
            }
        };
        if let Some(end) = end {
            for (index, node) in tree.extract_if(start..end, |_, _| true) {
                remember(index, node);
            }
        } else {
            for (index, node) in tree.extract_if(start.., |_, _| true) {
                remember(index, node);
            }
        }
    }

    fn prune_tree_view(&self) {
        let mut tree = lock_unpoison(&self.tree);
        while tree.len() > CORESTORE_TREE_VIEW_MAX_ENTRIES {
            // Keep the highest flat-tree indices. They are normally the newest
            // append frontier and therefore the most useful entries to retain.
            tree.pop_first();
        }
    }

    fn apply_staged(&mut self, staged: StagedCommit) {
        self.binding = Some(staged.binding);
        self.head_timestamp = staged.timestamp;
        *self
            .tree_length
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = staged.tree_length;
        self.user_data = staged.user_data;
        self.group = staged.group;
        self.pending.clear();
        self.pending_blocks.clear();
        self.prune_tree_view();
        if let Some(overlay) = &self.data_overlay {
            overlay
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .commit(staged.data_length);
        }
    }

    fn install_data_view(&mut self, storage: &mut Storage, binding: &CoreBinding, len: u64) {
        let overlay = Arc::new(StdMutex::new(DataOverlay::new(len)));
        storage.data = Box::new(CorestoreDataView::new(
            self.reader.clone(),
            binding.data_pointer,
            self.dependencies.clone(),
            self.tree.clone(),
            self.tree_length.clone(),
            overlay.clone(),
        ));
        self.data_overlay = Some(overlay);
    }

    pub(crate) async fn materialize(
        &mut self,
        storage: &mut Storage,
    ) -> Result<(), HypercoreError> {
        let binding = self
            .binding
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Corestore materialize requires an established binding".into(),
            })?
            .clone();
        let auth = read_auth(self.reader.as_ref(), &binding)?;
        if auth.discovery_key != binding.discovery_key
            || discovery_key(&auth.key) != binding.discovery_key
        {
            return Err(HypercoreError::InvalidChecksum {
                context: "Corestore auth/discovery key mapping is inconsistent".into(),
            });
        }
        let head = read_head(self.reader.as_ref(), &binding)?.unwrap_or_default();
        let hints = read_hints(self.reader.as_ref(), &binding)?.unwrap_or_default();
        let group = read_group(self.reader.as_ref(), &binding)?;
        // Opening a sparse core must not scan its complete Merkle namespace.
        // Hypercore needs only the authenticated roots to construct the live
        // tree; every other node is fetched by logical key on demand.
        let mut root_indices = Vec::new();
        flat_tree::full_roots(
            head.length
                .checked_mul(2)
                .ok_or_else(|| overflow("tree length"))?,
            &mut root_indices,
        );
        let mut tree_rows = Vec::with_capacity(root_indices.len());
        for index in root_indices {
            if let Some(node) = effective_tree_meta(
                self.reader.as_ref(),
                binding.data_pointer,
                &binding.dependencies,
                &self.tree,
                index,
            )? {
                tree_rows.push((index, node));
            }
        }
        *lock_unpoison(&self.tree) = tree_rows.iter().copied().collect();
        *self
            .tree_length
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = head.length;
        *self
            .dependencies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Arc::from(binding.dependencies.clone());
        // User data is keyed local metadata in HypercoreStorage. Do not scan
        // the complete namespace during open; point reads and explicit
        // enumeration use the logical Corestore reader on demand.
        self.user_data = Arc::new(HashMap::new());
        self.group = group.clone();
        self.group_key = group.as_ref().and_then(|g| g.key);
        self.head_timestamp = head.timestamp;
        let data_len = self.prefix_byte_length(head.length)?;

        let header = Header {
            key: auth.key,
            manifest: auth.manifest,
            key_pair: auth.key_pair,
            user_data: Vec::new(),
            tree: HeaderTree {
                fork: head.fork,
                length: head.length,
                root_hash: if head.length == 0 && head.root_hash == [0; 32] {
                    Box::new([])
                } else {
                    head.root_hash.to_vec().into_boxed_slice()
                },
                signature: head.signature.unwrap_or_default().into_boxed_slice(),
            },
            hints: HeaderHints {
                reorgs: Vec::new(),
                contiguous_length: hints.contiguous_length,
                remote_contiguous_length: hints.remote_contiguous_length,
                recovering: hints.recovering,
            },
        };

        for info in Oplog::materialize_header_infos(&header)? {
            apply_memory_info(storage, &info).await?;
        }
        for (index, node) in tree_rows {
            let mut bytes = [0u8; TREE_NODE_SIZE as usize];
            bytes[..8].copy_from_slice(&node.size.to_le_bytes());
            bytes[8..].copy_from_slice(&node.hash);
            apply_memory_info(
                storage,
                &StoreInfo::new_content(Store::Tree, index * TREE_NODE_SIZE, &bytes),
            )
            .await?;
        }
        if let Some(topic) = group.and_then(|g| g.key) {
            apply_memory_info(storage, &StoreInfo::new_content(Store::Group, 0, &topic)).await?;
        }
        self.install_data_view(storage, &binding, data_len);
        Ok(())
    }

    pub(crate) async fn commit(
        &mut self,
        storage: &mut Storage,
        infos: &[StoreInfo],
    ) -> Result<(), HypercoreError> {
        if infos.is_empty() {
            return Ok(());
        }
        self.observe(infos)?;
        self.pending.extend(infos.iter().cloned());

        let wrote_header_checkpoint = infos.iter().any(|info| {
            info.store == Store::Oplog
                && info.info_type == StoreInfoType::Content
                && !info.miss
                && info.index < 8192
        });
        let has_uncheckpointed_oplog = self.pending.iter().any(|info| {
            info.store == Store::Oplog
                && info.info_type == StoreInfoType::Content
                && !info.miss
                && info.index >= 8192
        });
        // Data and tree writes normally arrive before the oplog entry that
        // authenticates them. Publishing either one immediately would expose
        // an intermediate state that HypercoreStorage never exposes. A
        // bitfield write is the end of a standalone remote-block availability
        // update, while local append/truncate already has an uncheckpointed
        // oplog entry by then and waits for the header checkpoint below.
        let standalone_state = infos.iter().any(|info| {
            matches!(info.store, Store::Group | Store::Mark)
                || (info.store == Store::Bitfield && !has_uncheckpointed_oplog)
        });
        if !wrote_header_checkpoint && !standalone_state {
            return Ok(());
        }

        // Oplog entries can carry the new logical head until a later flush. The
        // The transient byte codec view contains the current logical Header
        // until the final Corestore batch is assembled.
        let header = read_runtime_header(storage).await?;
        // Data reads are asynchronous. Collect their logical results before
        // taking the per-database allocation/write mutex so this path never
        // holds a synchronous mutex guard across `.await`.
        let block_changes = self
            .collect_block_changes(storage, &self.pending, header.tree.length)
            .await?;
        let db = self.db.clone();
        let _guard = lock_unpoison(&db.write_lock);
        let cf = db.cf()?;
        let mut batch = CorestoreBatch::default();
        let mut store_head = self.db.read_store_head()?.unwrap_or(StoreHead {
            version: SCHEMA_VERSION,
            ..StoreHead::default()
        });
        if store_head.version == 0 {
            store_head.version = SCHEMA_VERSION;
        }
        if store_head.version != SCHEMA_VERSION {
            return Err(HypercoreError::InvalidOperation {
                context: format!(
                    "Unsupported Corestore schema version {}",
                    store_head.version
                ),
            });
        }
        let mut store_head_dirty = false;
        let binding = self.ensure_binding(
            &header,
            &mut batch,
            cf,
            &mut store_head,
            &mut store_head_dirty,
        )?;

        let previous_head = read_head(self.reader.as_ref(), &binding)?.unwrap_or_default();
        let mut next_root_hash = [0u8; 32];
        if header.tree.root_hash.len() == 32 {
            next_root_hash.copy_from_slice(&header.tree.root_hash);
        }
        let tree_changed = previous_head.fork != header.tree.fork
            || previous_head.length != header.tree.length
            || previous_head.root_hash != next_root_hash;
        let next_timestamp = if tree_changed {
            now_millis()
        } else {
            previous_head.timestamp
        };
        let next_user_data =
            self.write_header_records(&mut batch, cf, &binding, &header, next_timestamp)?;
        self.write_tree_changes(&mut batch, cf, &binding, &self.pending)?;
        self.write_page_changes(&mut batch, cf, &binding, &self.pending)?;
        self.write_block_changes(&mut batch, cf, &binding, block_changes);
        for op in &self.pending_blocks {
            match op {
                PendingBlockOp::Put(index, value) => {
                    batch.put_cf(cf, key_block(binding.data_pointer, *index), value)
                }
                PendingBlockOp::DeleteRange(start, end) => batch.delete_range_cf(
                    cf,
                    key_block(binding.data_pointer, *start),
                    end.map_or_else(
                        || key_block_infinity(binding.data_pointer),
                        |end| key_block(binding.data_pointer, end),
                    ),
                ),
            }
        }
        let next_group = self.write_group_record(
            &mut batch,
            cf,
            &binding,
            &header,
            next_timestamp,
            tree_changed,
            &mut store_head,
            &mut store_head_dirty,
        )?;
        if store_head_dirty {
            batch.put_cf(cf, key_store_head(), encode_store_head(&store_head));
        }

        // When the authenticated head is unchanged, the logical packed-data
        // length is unchanged too. Reuse the current data view length instead
        // of deriving it from physical Merkle nodes. A destructive audit is
        // allowed to prune those nodes while leaving the authenticated head
        // intact, and an unrelated oplog/group/bitfield checkpoint must remain
        // closable afterwards.
        let data_length = if tree_changed {
            self.prefix_byte_length(header.tree.length)?
        } else if let Some(overlay) = &self.data_overlay {
            overlay
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len
        } else {
            self.prefix_byte_length(header.tree.length)?
        };
        let staged = StagedCommit {
            batch,
            binding,
            timestamp: next_timestamp,
            tree_length: header.tree.length,
            data_length,
            user_data: next_user_data,
            group: next_group,
        };
        if let Some(transaction) = self.transaction.as_mut() {
            // Keep all RandomAccess-visible changes private until the outer
            // storage transaction publishes. `pending` intentionally remains
            // intact, so a later checkpoint rebuilds one final batch from the
            // committed Corestore state to the latest in-memory state.
            transaction.staged = Some(staged);
            self.refresh_atom_transaction_view();
        } else {
            let binding = staged.binding.clone();
            let data_length = staged.data_length;
            self.db.write(&staged.batch)?;
            self.apply_staged(staged);
            if self.data_overlay.is_none() {
                self.install_data_view(storage, &binding, data_length);
            }
        }
        Ok(())
    }

    fn observe(&mut self, infos: &[StoreInfo]) -> Result<(), HypercoreError> {
        for info in infos {
            if info.store == Store::Group {
                match info.info_type {
                    StoreInfoType::Content if !info.miss => {
                        let data = info.data.as_deref().ok_or_else(|| {
                            HypercoreError::InvalidOperation {
                                context: "Corestore group write is missing its data".into(),
                            }
                        })?;
                        if info.index != 0 || data.len() != 32 {
                            return Err(HypercoreError::CorruptStorage {
                                store: Store::Group,
                                context: Some(
                                    "Corestore group record must be exactly 32 bytes".into(),
                                ),
                            });
                        }
                        let mut group_key = [0u8; 32];
                        group_key.copy_from_slice(data);
                        self.group_key = Some(group_key);
                    }
                    StoreInfoType::Content => self.group_key = None,
                    StoreInfoType::Size if info.index == 0 => self.group_key = None,
                    StoreInfoType::Size if info.index == 32 => {}
                    StoreInfoType::Size => {
                        return Err(HypercoreError::CorruptStorage {
                            store: Store::Group,
                            context: Some(format!(
                                "Corestore group truncate must be 0 or 32 bytes, found {}",
                                info.index
                            )),
                        });
                    }
                }
                continue;
            }
            if info.store != Store::Tree {
                continue;
            }
            match info.info_type {
                StoreInfoType::Content if !info.miss => {
                    let data =
                        info.data
                            .as_deref()
                            .ok_or_else(|| HypercoreError::InvalidOperation {
                                context: "Corestore tree write is missing its data".into(),
                            })?;
                    if info.index % TREE_NODE_SIZE != 0
                        || !(data.len() as u64).is_multiple_of(TREE_NODE_SIZE)
                    {
                        return Err(HypercoreError::CorruptStorage {
                            store: Store::Tree,
                            context: Some("unaligned Corestore tree write".into()),
                        });
                    }
                    let base = info.index / TREE_NODE_SIZE;
                    let slots = u64::try_from(data.len() / TREE_NODE_SIZE as usize)
                        .map_err(|_| overflow("tree write slots"))?;
                    if slots != 0 {
                        base.checked_add(slots - 1)
                            .ok_or_else(|| overflow("tree write index"))?;
                    }
                    let mut tree = lock_unpoison(&self.tree);
                    let mut transaction = self.transaction.as_mut();
                    for (slot, record) in data
                        .as_chunks::<{ TREE_NODE_SIZE as usize }>()
                        .0
                        .iter()
                        .enumerate()
                    {
                        let index = base + slot as u64;
                        let mut size_bytes = [0u8; 8];
                        size_bytes.copy_from_slice(&record[..8]);
                        let size = u64::from_le_bytes(size_bytes);
                        let mut hash = [0u8; 32];
                        hash.copy_from_slice(&record[8..40]);
                        let old = tree.insert(index, TreeMeta { size, hash });
                        if let Some(transaction) = transaction.as_deref_mut() {
                            transaction.tree_undo.entry(index).or_insert(old);
                        }
                    }
                }
                StoreInfoType::Content => {
                    let length = info.length.unwrap_or(0);
                    let start = info.index / TREE_NODE_SIZE;
                    let end = info
                        .index
                        .checked_add(length)
                        .ok_or_else(|| overflow("tree delete range"))?
                        .div_ceil(TREE_NODE_SIZE);
                    self.remove_tree_view_range(start, Some(end));
                }
                StoreInfoType::Size => {
                    let start = info.index.div_ceil(TREE_NODE_SIZE);
                    self.remove_tree_view_range(start, None);
                }
            }
        }
        Ok(())
    }

    fn ensure_binding(
        &self,
        header: &Header,
        batch: &mut CorestoreBatch,
        cf: CorestoreCf,
        store_head: &mut StoreHead,
        store_head_dirty: &mut bool,
    ) -> Result<CoreBinding, HypercoreError> {
        let dkey = discovery_key(&header.key);
        if let Some(existing) = self.binding.as_ref() {
            if existing.discovery_key != dkey {
                return Err(HypercoreError::InvalidChecksum {
                    context: "Corestore discovery key changed while storage was open".into(),
                });
            }
            return Ok(existing.clone());
        }
        if let Some(existing) = lookup_core(&self.db, dkey)? {
            return Ok(existing);
        }

        let core_pointer = store_head.cores;
        let data_pointer = store_head.datas;
        store_head.cores = advance_index_pointer(store_head.cores, "core pointer")?;
        store_head.datas = advance_index_pointer(store_head.datas, "data pointer")?;
        if store_head.default_discovery_key.is_none() {
            store_head.default_discovery_key = Some(dkey);
        }
        *store_head_dirty = true;
        let binding = CoreBinding {
            discovery_key: dkey,
            core_pointer,
            data_pointer,
            default_data_pointer: data_pointer,
            dependencies: Vec::new(),
        };

        batch.put_cf(
            cf,
            key_core_by_dkey(&dkey),
            encode_core_record(&CoreRecord {
                version: CORE_VERSION,
                core_pointer,
                data_pointer,
                alias: None,
            }),
        );
        Ok(binding)
    }

    fn write_header_records(
        &self,
        batch: &mut CorestoreBatch,
        cf: CorestoreCf,
        binding: &CoreBinding,
        header: &Header,
        timestamp: u64,
    ) -> Result<CorestoreUserDataMap, HypercoreError> {
        let auth = AuthRecord {
            key: header.key,
            discovery_key: binding.discovery_key,
            manifest: header.manifest.clone(),
            key_pair: header.key_pair.clone(),
            // Hypercore 11's Core currently does not update this legacy auth field
            // after initial creation. Preserve an existing value instead of
            // fabricating one from the Rust encryption provider.
            encryption_key: self
                .db
                .get(&key_auth(binding.core_pointer))?
                .map(|raw| decode_auth(&raw))
                .transpose()?
                .and_then(|a| a.encryption_key),
        };
        batch.put_cf(cf, key_auth(binding.core_pointer), encode_auth(&auth)?);

        let mut root_hash = [0u8; 32];
        if header.tree.root_hash.len() == 32 {
            root_hash.copy_from_slice(&header.tree.root_hash);
        }
        let head = HeadRecord {
            fork: header.tree.fork,
            length: header.tree.length,
            root_hash,
            signature: (!header.tree.signature.is_empty()).then(|| header.tree.signature.to_vec()),
            timestamp,
        };
        batch.put_cf(cf, key_head(binding.data_pointer), encode_head(&head));
        batch.put_cf(
            cf,
            key_hints(binding.data_pointer),
            encode_hints(&HintsRecord {
                contiguous_length: header.hints.contiguous_length,
                remote_contiguous_length: header.hints.remote_contiguous_length,
                recovering: header.hints.recovering,
            }),
        );

        let mut next = HashMap::with_capacity(header.user_data.len());
        for entry in &header.user_data {
            if let Some(existing) = self.user_data.get(&entry.key)
                && existing.as_ref() == entry.value.as_slice()
            {
                next.insert(entry.key.clone(), existing.clone());
                continue;
            }

            let value: Arc<[u8]> = Arc::from(entry.value.as_slice());
            Arc::make_mut(&mut batch.ops).push(CorestoreOp::Put(
                Arc::from(key_user_data(binding.data_pointer, &entry.key)),
                value.clone(),
            ));
            next.insert(entry.key.clone(), value);
        }
        for key in self.user_data.keys() {
            if !next.contains_key(key) {
                batch.delete_cf(cf, key_user_data(binding.data_pointer, key));
            }
        }
        Ok(Arc::new(next))
    }

    fn write_tree_changes(
        &self,
        batch: &mut CorestoreBatch,
        cf: CorestoreCf,
        binding: &CoreBinding,
        infos: &[StoreInfo],
    ) -> Result<(), HypercoreError> {
        let tree = lock_unpoison(&self.tree);
        for info in infos.iter().filter(|info| info.store == Store::Tree) {
            match info.info_type {
                StoreInfoType::Content if !info.miss => {
                    let Some(data) = info.data.as_deref() else {
                        continue;
                    };
                    let base = info.index / TREE_NODE_SIZE;
                    for (slot, _) in data
                        .as_chunks::<{ TREE_NODE_SIZE as usize }>()
                        .0
                        .iter()
                        .enumerate()
                    {
                        let index = base + slot as u64;
                        let Some(node) = tree.get(&index) else {
                            continue;
                        };
                        batch.put_cf(
                            cf,
                            key_tree(binding.data_pointer, index),
                            encode_tree_node(index, node),
                        );
                    }
                }
                StoreInfoType::Content => {
                    let start = info.index / TREE_NODE_SIZE;
                    let end = info
                        .index
                        .checked_add(info.length.unwrap_or(0))
                        .ok_or_else(|| overflow("tree delete range"))?
                        .div_ceil(TREE_NODE_SIZE);
                    batch.delete_range_cf(
                        cf,
                        key_tree(binding.data_pointer, start),
                        key_tree(binding.data_pointer, end),
                    );
                }
                StoreInfoType::Size => {
                    let start = info.index.div_ceil(TREE_NODE_SIZE);
                    batch.delete_range_cf(
                        cf,
                        key_tree(binding.data_pointer, start),
                        key_tree_infinity(binding.data_pointer),
                    );
                }
            }
        }
        Ok(())
    }

    fn write_page_changes(
        &self,
        batch: &mut CorestoreBatch,
        cf: CorestoreCf,
        binding: &CoreBinding,
        infos: &[StoreInfo],
    ) -> Result<(), HypercoreError> {
        if !binding.is_default() {
            // Hypercore 11.35.4 does not persist bitfield/mark pages for named
            // SessionState storage; its keyed suffix blocks remain directly
            // readable through SessionState.getBlock.
            return Ok(());
        }
        for info in infos {
            let (is_mark, is_page) = (
                info.store == Store::Mark,
                info.store == Store::Bitfield || info.store == Store::Mark,
            );
            if !is_page {
                continue;
            }
            let key = |index| {
                if is_mark {
                    key_mark(binding.data_pointer, index)
                } else {
                    key_bitfield(binding.data_pointer, index)
                }
            };
            let infinity = || {
                if is_mark {
                    key_mark_infinity(binding.data_pointer)
                } else {
                    key_bitfield_infinity(binding.data_pointer)
                }
            };
            match info.info_type {
                StoreInfoType::Content if !info.miss => {
                    let Some(data) = info.data.as_deref() else {
                        continue;
                    };
                    if info.index % BITFIELD_PAGE_BYTES != 0
                        || !(data.len() as u64).is_multiple_of(BITFIELD_PAGE_BYTES)
                    {
                        return Err(HypercoreError::CorruptStorage {
                            store: info.store.clone(),
                            context: Some("unaligned Corestore bitfield page write".into()),
                        });
                    }
                    let base = info.index / BITFIELD_PAGE_BYTES;
                    for (slot, page) in data
                        .as_chunks::<{ BITFIELD_PAGE_BYTES as usize }>()
                        .0
                        .iter()
                        .enumerate()
                    {
                        let index = base + slot as u64;
                        if page.iter().any(|b| *b != 0) {
                            batch.put_cf(cf, key(index), page);
                        } else {
                            batch.delete_cf(cf, key(index));
                        }
                    }
                }
                StoreInfoType::Content => {
                    let start = info.index / BITFIELD_PAGE_BYTES;
                    let end = info
                        .index
                        .checked_add(info.length.unwrap_or(0))
                        .ok_or_else(|| overflow("bitfield delete range"))?
                        .div_ceil(BITFIELD_PAGE_BYTES);
                    batch.delete_range_cf(cf, key(start), key(end));
                }
                StoreInfoType::Size => {
                    let start = info.index.div_ceil(BITFIELD_PAGE_BYTES);
                    batch.delete_range_cf(cf, key(start), infinity());
                }
            }
        }
        Ok(())
    }

    async fn collect_block_changes(
        &self,
        storage: &mut Storage,
        infos: &[StoreInfo],
        logical_length: u64,
    ) -> Result<BlockCommitChanges, HypercoreError> {
        // Native Corestore mutations are staged by logical block index and are
        // appended to the final RocksDB batch separately. Only translate an
        // actual legacy packed-Data StoreInfo here. Tree writes alone must not
        // trigger a packed byte-range read, otherwise a native append would try
        // to read its not-yet-published block back through CorestoreDataView.
        //
        // Keep the legacy byte ranges compact here instead of expanding them
        // into a BTreeSet of every affected block. Sorted ranges let the lazy
        // tree walk emit each candidate at most once while carrying its byte
        // offset forward from the previous block.
        let mut ranges = Vec::with_capacity(infos.len());
        let mut truncate_offset = None;
        #[cfg(test)]
        if infos.iter().any(|info| info.store == Store::Data) {
            eprintln!(
                "DEBUG collect_block_changes logical_length={logical_length} infos={infos:?}"
            );
        }
        for info in infos.iter().filter(|info| info.store == Store::Data) {
            match info.info_type {
                StoreInfoType::Content => {
                    let length = info
                        .length
                        .unwrap_or_else(|| info.data.as_deref().map_or(0, |d| d.len() as u64));
                    let end = info
                        .index
                        .checked_add(length)
                        .ok_or_else(|| overflow("data change range"))?;
                    ranges.push(DataChangeRange {
                        start: info.index,
                        end,
                        empty: length == 0,
                    });
                }
                StoreInfoType::Size => truncate_offset = Some(info.index),
            }
        }
        ranges.sort_unstable_by_key(|range| (range.start, range.end, range.empty));

        let data_pointer = self
            .binding
            .as_ref()
            .map_or(0, |binding| binding.data_pointer);
        let dependencies = self
            .dependencies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let mut blocks = Vec::new();
        let mut last_candidate = None;

        for range in ranges {
            let Some((mut index, mut block_start, mut size)) = tree_block_span_for_offset_lazy(
                self.reader.as_ref(),
                data_pointer,
                &dependencies,
                &self.tree,
                logical_length,
                range.start,
            )?
            else {
                continue;
            };

            if range.empty {
                if last_candidate.is_none_or(|last| index > last) {
                    let bytes = if !block_available(storage, index).await? {
                        None
                    } else if size == 0 {
                        Some(Box::<[u8]>::default())
                    } else {
                        Some(
                            storage
                                .data
                                .read(block_start, size)
                                .await
                                .map_err(map_random_access_err)?
                                .into_boxed_slice(),
                        )
                    };
                    blocks.push((index, bytes));
                    last_candidate = Some(index);
                }
                continue;
            }

            if let Some(last) = last_candidate
                && index <= last
            {
                index = last.checked_add(1).ok_or_else(|| overflow("block index"))?;
                if index >= logical_length {
                    continue;
                }
                block_start = tree_prefix_byte_length_lazy(
                    self.reader.as_ref(),
                    data_pointer,
                    &dependencies,
                    &self.tree,
                    index,
                )?;
                size = tree_node_size_lazy(
                    self.reader.as_ref(),
                    data_pointer,
                    &dependencies,
                    &self.tree,
                    index.checked_mul(2).ok_or_else(|| overflow("tree index"))?,
                )?;
            }

            while index < logical_length && block_start < range.end {
                let block_end = block_start
                    .checked_add(size)
                    .ok_or_else(|| overflow("data block end"))?;
                let bytes = if !block_available(storage, index).await? {
                    None
                } else if size == 0 {
                    Some(Box::<[u8]>::default())
                } else {
                    Some(
                        storage
                            .data
                            .read(block_start, size)
                            .await
                            .map_err(map_random_access_err)?
                            .into_boxed_slice(),
                    )
                };
                blocks.push((index, bytes));
                last_candidate = Some(index);

                index = index
                    .checked_add(1)
                    .ok_or_else(|| overflow("block index"))?;
                block_start = block_end;
                if index < logical_length && block_start < range.end {
                    size = tree_node_size_lazy(
                        self.reader.as_ref(),
                        data_pointer,
                        &dependencies,
                        &self.tree,
                        index.checked_mul(2).ok_or_else(|| overflow("tree index"))?,
                    )?;
                }
            }
        }

        Ok(BlockCommitChanges {
            truncate_from: truncate_offset.map(|_| logical_length),
            blocks,
        })
    }

    fn write_block_changes(
        &self,
        batch: &mut CorestoreBatch,
        cf: CorestoreCf,
        binding: &CoreBinding,
        changes: BlockCommitChanges,
    ) {
        if let Some(logical_length) = changes.truncate_from {
            batch.delete_range_cf(
                cf,
                key_block(binding.data_pointer, logical_length),
                key_block_infinity(binding.data_pointer),
            );
        }
        for (index, bytes) in changes.blocks {
            let key = key_block(binding.data_pointer, index);
            if let Some(bytes) = bytes {
                batch.put_cf(cf, key, bytes);
            } else {
                batch.delete_cf(cf, key);
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "group-record commit path keeps borrowed transaction state explicit"
    )]
    fn write_group_record(
        &self,
        batch: &mut CorestoreBatch,
        cf: CorestoreCf,
        binding: &CoreBinding,
        header: &Header,
        timestamp: u64,
        tree_changed: bool,
        store_head: &mut StoreHead,
        store_head_dirty: &mut bool,
    ) -> Result<Option<GroupRecord>, HypercoreError> {
        if !binding.is_default() {
            return Ok(self.group.clone());
        }
        let topic = self.group_key;
        let Some(topic) = topic else {
            if let Some(old) = self.group.as_ref() {
                // hypercore-storage 3.2.1 fixed setGroup/deleteGroup to use the
                // core pointer, matching CoreRX.getGroup.
                batch.delete_cf(cf, key_core_group(binding.core_pointer));
                if self.head_timestamp != 0 {
                    batch.delete_cf(
                        cf,
                        key_group_entry(old.pointer, self.head_timestamp, binding.core_pointer),
                    );
                }
            }
            return Ok(None);
        };
        // A staged storage transaction can live for longer than one RocksDB
        // write lock. Reserving a new group pointer while it is staged would
        // allow an unrelated writer to reserve the same pointer before this
        // transaction publishes. Existing groups are safe because their
        // pointer is already durable and immutable.
        if self.transaction.is_some() && self.db.get(&key_group_by_topic(&topic))?.is_none() {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot create a new Corestore group inside a staged storage \
                          transaction; create the group before starting the transaction"
                    .into(),
            });
        }
        let group = ensure_group(&self.db, batch, cf, topic, store_head, store_head_dirty)?;
        batch.put_cf(
            cf,
            key_core_group(binding.core_pointer),
            encode_group(&group),
        );
        if let Some(old) = self.group.as_ref()
            && self.head_timestamp != 0
            && (old.pointer != group.pointer || (tree_changed && self.head_timestamp != timestamp))
        {
            batch.delete_cf(
                cf,
                key_group_entry(old.pointer, self.head_timestamp, binding.core_pointer),
            );
        }
        if tree_changed {
            batch.put_cf(
                cf,
                key_group_entry(group.pointer, timestamp, binding.core_pointer),
                header.key,
            );
        }
        Ok(Some(group))
    }

    fn prefix_byte_length(&self, block_index: u64) -> Result<u64, HypercoreError> {
        let data_pointer = self
            .binding
            .as_ref()
            .map_or(0, |binding| binding.data_pointer);
        let dependencies = self
            .dependencies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        tree_prefix_byte_length_lazy(
            self.reader.as_ref(),
            data_pointer,
            &dependencies,
            &self.tree,
            block_index,
        )
    }

    pub(crate) fn read_instruction(
        &self,
        instruction: &StoreInfoInstruction,
    ) -> Result<Option<StoreInfo>, HypercoreError> {
        if instruction.store != Store::Tree
            || instruction.info_type != StoreInfoType::Content
            || instruction.length != Some(TREE_NODE_SIZE)
            || !instruction.index.is_multiple_of(TREE_NODE_SIZE)
        {
            return Ok(None);
        }
        let index = instruction.index / TREE_NODE_SIZE;
        let Some(binding) = self.binding.as_ref() else {
            return Ok(None);
        };
        let dependencies = self
            .dependencies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let node = effective_tree_meta(
            self.reader.as_ref(),
            binding.data_pointer,
            &dependencies,
            &self.tree,
            index,
        )?;
        match node {
            Some(node) => {
                let mut bytes = [0u8; TREE_NODE_SIZE as usize];
                bytes[..8].copy_from_slice(&node.size.to_le_bytes());
                bytes[8..].copy_from_slice(&node.hash);
                Ok(Some(StoreInfo::new_content(
                    Store::Tree,
                    instruction.index,
                    &bytes,
                )))
            }
            None if instruction.allow_miss => Ok(Some(StoreInfo::new_content_miss(
                Store::Tree,
                instruction.index,
            ))),
            None => Err(HypercoreError::InvalidOperation {
                context: format!("Missing Corestore tree node {index}"),
            }),
        }
    }
}

/// Commit several staged root-core publications as one RocksDB write.
///
/// Every prepared publication must belong to the same open Corestore. The
/// caller performs that preflight before mutating any participant, but keep the
/// check here as a final invariant so this function can never silently degrade
/// a SharedAtom into multiple database transactions.
pub(crate) fn commit_prepared(commits: &[PreparedCorestoreCommit]) -> Result<(), HypercoreError> {
    let Some(first) = commits.first() else {
        return Ok(());
    };
    if commits
        .iter()
        .skip(1)
        .any(|commit| !Arc::ptr_eq(&first.db, &commit.db))
    {
        return Err(HypercoreError::InvalidOperation {
            context: "Prepared Corestore commits belong to different databases".into(),
        });
    }

    let _guard = first
        .db
        .write_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // RocksDB can absorb every participant directly into one native WriteBatch.
    // Do not clone or concatenate prepared logical op arrays. Each participant
    // publishes its staged batch first and its direct-operation suffix second.
    first.db.write_batches(
        commits
            .iter()
            .flat_map(|commit| commit.batches.iter())
            .filter(|batch| !batch.is_empty()),
    )
}

async fn block_available(storage: &mut Storage, index: u64) -> Result<bool, HypercoreError> {
    let byte_index = index >> 3;
    let len = storage
        .bitfield
        .len()
        .await
        .map_err(map_random_access_err)?;
    if byte_index >= len {
        return Ok(false);
    }
    let byte = storage
        .bitfield
        .read(byte_index, 1)
        .await
        .map_err(map_random_access_err)?;
    Ok(byte.first().is_some_and(|b| b & (1 << (index & 7)) != 0))
}

async fn read_runtime_header(storage: &mut Storage) -> Result<Header, HypercoreError> {
    let instructions = match Oplog::open(&None, &None, &None, false, false, true, None)? {
        Either::Left(instructions) => instructions,
        Either::Right(_) => {
            return Err(HypercoreError::InvalidOperation {
                context: "Oplog opened without requesting runtime header storage".into(),
            });
        }
    };
    let infos = storage.read_infos(&instructions).await?;
    match Oplog::open(&None, &None, &None, false, false, true, Some(&infos))? {
        Either::Right(outcome) => Ok(outcome.header),
        Either::Left(_) => Err(HypercoreError::InvalidOperation {
            context: "Could not decode in-memory Corestore header view".into(),
        }),
    }
}

async fn apply_memory_info(storage: &mut Storage, info: &StoreInfo) -> Result<(), HypercoreError> {
    let target = storage.get_random_access_mut(&info.store);
    match info.info_type {
        StoreInfoType::Content if !info.miss => {
            let data = info
                .data
                .as_deref()
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: format!(
                        "Corestore memory write for {} at index {} is missing its data",
                        info.store, info.index
                    ),
                })?;
            target
                .write(info.index, data)
                .await
                .map_err(map_random_access_err)?;
        }
        StoreInfoType::Content => {
            let length = info
                .length
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: format!(
                        "Corestore memory delete for {} at index {} is missing its length",
                        info.store, info.index
                    ),
                })?;
            target
                .del(info.index, length)
                .await
                .map_err(map_random_access_err)?;
        }
        StoreInfoType::Size => {
            target
                .truncate(info.index)
                .await
                .map_err(map_random_access_err)?;
        }
    }
    Ok(())
}

fn lookup_core(db: &CorestoreDb, dkey: [u8; 32]) -> Result<Option<CoreBinding>, HypercoreError> {
    let Some(mut record) = read_core_record(db, &dkey)? else {
        return Ok(None);
    };
    if record.version == 0 {
        migrate_legacy_core_v0(db, dkey, &mut record)?;
    }
    if record.version == 1 {
        // migrations/1 updates only the Corestore core record version after
        // confirming auth exists. The auth check also protects an incomplete
        // allocation from being promoted.
        if db.get(&key_auth(record.core_pointer))?.is_some() {
            record.version = CORE_VERSION;
            let mut batch = CorestoreBatch::default();
            batch.put_cf(
                db.cf()?,
                key_core_by_dkey(&dkey),
                encode_core_record(&record),
            );
            if let Some(alias) = &record.alias {
                batch.put_cf(db.cf()?, key_core_by_alias(alias), dkey);
            }
            db.write(&batch)?;
        }
    }
    if record.version != CORE_VERSION {
        return Err(HypercoreError::InvalidOperation {
            context: format!("Unsupported Corestore core version {}", record.version),
        });
    }
    let mut binding = CoreBinding {
        discovery_key: dkey,
        core_pointer: record.core_pointer,
        data_pointer: record.data_pointer,
        default_data_pointer: record.data_pointer,
        dependencies: Vec::new(),
    };
    binding.dependencies = load_dependency_chain(db, binding.data_pointer)?;
    Ok(Some(binding))
}

fn read_core_record(
    db: &CorestoreDb,
    dkey: &[u8; 32],
) -> Result<Option<CoreRecord>, HypercoreError> {
    db.get(&key_core_by_dkey(dkey))?
        .map(|raw| decode_core_record(&raw))
        .transpose()
}

fn read_legacy_oplog(directory: &Path) -> Result<crate::oplog::LegacyOplogOpen, HypercoreError> {
    let oplog_path = directory.join("oplog");
    let oplog_file = match File::open(&oplog_path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if oplog_file.metadata()?.len() > LEGACY_OPLOG_MAX_BYTES {
        return Err(HypercoreError::CorruptStorage {
            store: Store::Oplog,
            context: Some(format!(
                "legacy oplog exceeds {LEGACY_OPLOG_MAX_BYTES} bytes"
            )),
        });
    }
    let mut oplog = Vec::new();
    oplog_file
        .take(LEGACY_OPLOG_MAX_BYTES)
        .read_to_end(&mut oplog)?;
    let header_path = directory.join("header");
    let external = match File::open(&header_path) {
        Ok(file) => {
            if file.metadata()?.len() > MAX_EXTERNAL_HEADER_BYTES {
                return Err(HypercoreError::CorruptStorage {
                    store: Store::Header,
                    context: Some(format!(
                        "legacy external header exceeds {MAX_EXTERNAL_HEADER_BYTES} bytes"
                    )),
                });
            }
            let mut header = Vec::new();
            file.take(MAX_EXTERNAL_HEADER_BYTES)
                .read_to_end(&mut header)?;
            header
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    Oplog::open_legacy_migration(&oplog, &external)
}

fn legacy_core_directories(root: &Path) -> Result<Vec<PathBuf>, HypercoreError> {
    let mut result = Vec::new();
    let first = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(result),
        Err(error) => return Err(error.into()),
    };
    for a in first {
        let a = a?;
        if !a.file_type()?.is_dir() {
            continue;
        }
        for b in std::fs::read_dir(a.path())? {
            let b = b?;
            if !b.file_type()?.is_dir() {
                continue;
            }
            for core in std::fs::read_dir(b.path())? {
                let core = core?;
                if core.file_type()?.is_dir() {
                    result.push(core.path());
                }
            }
        }
    }
    // Migration 0 fills a stack from readdir order and consumes it with pop().
    // Preserve that ordering instead of sorting, because core/data pointer
    // allocation is persisted and therefore observable in the logical DB.
    result.reverse();
    Ok(result)
}

fn legacy_core_path(root: &Path, dkey: &[u8; 32]) -> PathBuf {
    let hex = hex_lower(dkey);
    root.join("cores")
        .join(&hex[..2])
        .join(&hex[2..4])
        .join(hex)
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 15) as usize] as char);
    }
    out
}

fn tree_meta_from_node(node: &Node) -> Result<TreeMeta, HypercoreError> {
    let hash: [u8; 32] =
        node.hash
            .as_slice()
            .try_into()
            .map_err(|_| HypercoreError::CorruptStorage {
                store: Store::Tree,
                context: Some(format!(
                    "Legacy tree node {} hash must be 32 bytes",
                    node.index
                )),
            })?;
    Ok(TreeMeta {
        size: node.length,
        hash,
    })
}

fn read_legacy_tree_meta(path: &Path, index: u64) -> Result<Option<TreeMeta>, HypercoreError> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let offset = index
        .checked_mul(TREE_NODE_SIZE)
        .ok_or_else(|| overflow("legacy tree offset"))?;
    let end = offset
        .checked_add(TREE_NODE_SIZE)
        .ok_or_else(|| overflow("legacy tree record end"))?;
    if file.metadata()?.len() < end {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut raw = [0u8; TREE_NODE_SIZE as usize];
    file.read_exact(&mut raw)?;
    if raw.iter().all(|byte| *byte == 0) {
        return Ok(None);
    }
    let mut size_bytes = [0u8; 8];
    size_bytes.copy_from_slice(&raw[..8]);
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&raw[8..]);
    Ok(Some(TreeMeta {
        size: u64::from_le_bytes(size_bytes),
        hash,
    }))
}

fn migrate_legacy_core_v0(
    db: &CorestoreDb,
    dkey: [u8; 32],
    record: &mut CoreRecord,
) -> Result<(), HypercoreError> {
    let Some(auth_raw) = db.get(&key_auth(record.core_pointer))? else {
        return Ok(());
    };
    let auth = decode_auth(&auth_raw)?;
    let head = db
        .get(&key_head(record.data_pointer))?
        .map(|raw| decode_head(&raw))
        .transpose()?;
    let directory = legacy_core_path(&db.root, &dkey);

    if head.as_ref().is_none_or(|head| head.length == 0) {
        commit_legacy_core_version(db, dkey, record)?;
        gc_legacy_core_path(&db.root, &directory);
        return Ok(());
    }
    let Some(head) = head else {
        return Ok(());
    };

    let Some((_oplog_header, entries)) = read_legacy_oplog(&directory)? else {
        if auth.key_pair.is_some() {
            return Err(HypercoreError::InvalidOperation {
                context: format!(
                    "No oplog available writable core for {}, length = {}",
                    directory.join("oplog").display(),
                    head.length
                ),
            });
        }
        let cf = db.cf()?;
        let mut batch = CorestoreBatch::default();
        batch.delete_range_cf(
            cf,
            key_block(record.data_pointer, 0),
            key_block_infinity(record.data_pointer),
        );
        batch.delete_range_cf(
            cf,
            key_tree(record.data_pointer, 0),
            key_tree_infinity(record.data_pointer),
        );
        batch.delete_range_cf(
            cf,
            key_bitfield(record.data_pointer, 0),
            key_bitfield_infinity(record.data_pointer),
        );
        batch.delete_cf(cf, key_head(record.data_pointer));
        // JS publishes the destructive repair first and promotes the core
        // version in a later write. A crash between them must remain retryable.
        db.write(&batch)?;
        commit_legacy_core_version(db, dkey, record)?;
        gc_legacy_core_path(&db.root, &directory);
        return Ok(());
    };

    migrate_legacy_tree_file(db, record.data_pointer, &directory.join("tree"))?;

    let mut header_bits = BTreeMap::<u64, bool>::new();
    for entry in entries.iter() {
        let Some(update) = &entry.bitfield else {
            continue;
        };
        let end = update
            .start
            .checked_add(update.length)
            .ok_or_else(|| overflow("legacy bitfield update"))?;
        for index in update.start..end {
            header_bits.insert(index, !update.drop);
        }
    }

    let bitfield = match File::open(directory.join("bitfield")) {
        Ok(file) => Some(file),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let roots = legacy_roots_from_storage(db, record.data_pointer, head.length)?;
    let mut pages = BTreeMap::<u64, Vec<u8>>::new();
    let mut data = File::open(directory.join("data"))?;

    if let Some(bitfield) = bitfield {
        let max_bytes = head
            .length
            .checked_add(7)
            .ok_or_else(|| overflow("legacy bitfield length"))?
            / 8;
        let mut bitfield = BufReader::new(bitfield).take(max_bytes);
        let mut buffer = [0u8; 8192];
        let mut byte_offset = 0u64;
        loop {
            let read = bitfield.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            for (offset, byte) in buffer[..read].iter().copied().enumerate() {
                if byte == 0 {
                    continue;
                }
                let byte_index = byte_offset
                    .checked_add(offset as u64)
                    .ok_or_else(|| overflow("legacy bitfield byte index"))?;
                for bit in 0..8u64 {
                    if byte & (1u8 << bit) == 0 {
                        continue;
                    }
                    let index = byte_index
                        .checked_mul(8)
                        .and_then(|n| n.checked_add(bit))
                        .ok_or_else(|| overflow("legacy bitfield index"))?;
                    if index >= head.length || header_bits.get(&index) == Some(&false) {
                        continue;
                    }
                    migrate_legacy_block(db, record.data_pointer, index, &roots, &mut data)?;
                    set_page_bit(&mut pages, index);
                }
            }
            byte_offset = byte_offset
                .checked_add(read as u64)
                .ok_or_else(|| overflow("legacy bitfield byte offset"))?;
        }
    }

    for (&index, &present) in &header_bits {
        if !present || index >= head.length {
            continue;
        }
        migrate_legacy_block(db, record.data_pointer, index, &roots, &mut data)?;
        set_page_bit(&mut pages, index);
    }

    let contiguous = contiguous_page_prefix(&pages, head.length);
    let cf = db.cf()?;
    let mut pages_batch = CorestoreBatch::default();
    for (index, page) in pages {
        pages_batch.put_cf(cf, key_bitfield(record.data_pointer, index), page);
    }
    if contiguous != 0 {
        pages_batch.put_cf(
            cf,
            key_hints(record.data_pointer),
            encode_hints(&HintsRecord {
                contiguous_length: contiguous,
                ..HintsRecord::default()
            }),
        );
    }
    db.write(&pages_batch)?;

    commit_legacy_core_version(db, dkey, record)?;
    gc_legacy_core_path(&db.root, &directory);
    Ok(())
}

fn migrate_legacy_tree_file(
    db: &CorestoreDb,
    data_pointer: u64,
    path: &Path,
) -> Result<(), HypercoreError> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let cf = db.cf()?;
    let mut index = 0u64;
    loop {
        let mut raw = [0u8; TREE_NODE_SIZE as usize];
        let mut filled = 0usize;
        while filled < raw.len() {
            match file.read(&mut raw[filled..])? {
                0 if filled == 0 => return Ok(()),
                0 => {
                    return Err(HypercoreError::CorruptStorage {
                        store: Store::Tree,
                        context: Some("Partial legacy tree record during migration".into()),
                    });
                }
                count => filled += count,
            }
        }
        if raw.iter().any(|byte| *byte != 0) {
            let mut size_bytes = [0u8; 8];
            size_bytes.copy_from_slice(&raw[..8]);
            let mut hash = [0u8; 32];
            hash.copy_from_slice(&raw[8..]);
            let meta = TreeMeta {
                size: u64::from_le_bytes(size_bytes),
                hash,
            };
            let mut batch = CorestoreBatch::default();
            batch.put_cf(
                cf,
                key_tree(data_pointer, index),
                encode_tree_node(index, &meta),
            );
            db.write(&batch)?;
        }
        index = index
            .checked_add(1)
            .ok_or_else(|| overflow("legacy tree index"))?;
    }
}

fn legacy_roots_from_storage(
    db: &CorestoreDb,
    data_pointer: u64,
    length: u64,
) -> Result<Vec<(u64, TreeMeta)>, HypercoreError> {
    let mut indices = Vec::new();
    flat_tree::full_roots(
        length
            .checked_mul(2)
            .ok_or_else(|| overflow("legacy root length"))?,
        &mut indices,
    );
    let mut roots = Vec::with_capacity(indices.len());
    for index in indices {
        let meta = legacy_tree_meta_db(db, data_pointer, index)?.ok_or_else(|| {
            HypercoreError::CorruptStorage {
                store: Store::Tree,
                context: Some(format!("Node not found during migration: {index}")),
            }
        })?;
        roots.push((index, meta));
    }
    Ok(roots)
}

fn legacy_tree_meta_db(
    db: &CorestoreDb,
    data_pointer: u64,
    index: u64,
) -> Result<Option<TreeMeta>, HypercoreError> {
    db.get(&key_tree(data_pointer, index))?
        .map(|raw| decode_tree_node(&raw).map(|(_, meta)| meta))
        .transpose()
}

fn legacy_byte_range(
    db: &CorestoreDb,
    data_pointer: u64,
    mut index: u64,
    roots: &[(u64, TreeMeta)],
) -> Result<(u64, u64), HypercoreError> {
    let node = legacy_tree_meta_db(db, data_pointer, index)?.ok_or_else(|| {
        HypercoreError::CorruptStorage {
            store: Store::Tree,
            context: Some(format!("Node not found during migration: {index}")),
        }
    })?;
    if index == 0 {
        return Ok((0, node.size));
    }
    if index & 1 == 1 {
        index = flat_tree::left_span(index);
    }

    let mut head = 0u64;
    let mut offset = 0u64;
    for (root_index, root) in roots {
        let delta = root_index
            .checked_sub(head)
            .and_then(|n| n.checked_add(1))
            .ok_or_else(|| overflow("legacy tree offset"))?;
        head = head
            .checked_add(
                delta
                    .checked_mul(2)
                    .ok_or_else(|| overflow("legacy tree offset"))?,
            )
            .ok_or_else(|| overflow("legacy tree offset"))?;
        if index >= head {
            offset = offset
                .checked_add(root.size)
                .ok_or_else(|| overflow("legacy byte offset"))?;
            continue;
        }
        let mut iter = flat_tree::Iterator::new(*root_index);
        while iter.index() != index {
            if index < iter.index() {
                iter.left_child();
            } else {
                let left = iter.left_child();
                let left = legacy_tree_meta_db(db, data_pointer, left)?.ok_or_else(|| {
                    HypercoreError::CorruptStorage {
                        store: Store::Tree,
                        context: Some(format!("Node not found during migration: {left}")),
                    }
                })?;
                offset = offset
                    .checked_add(left.size)
                    .ok_or_else(|| overflow("legacy byte offset"))?;
                iter.sibling();
            }
        }
        return Ok((offset, node.size));
    }
    Err(HypercoreError::CorruptStorage {
        store: Store::Tree,
        context: Some("Failed to find offset during legacy migration".into()),
    })
}

fn migrate_legacy_block(
    db: &CorestoreDb,
    data_pointer: u64,
    block_index: u64,
    roots: &[(u64, TreeMeta)],
    data: &mut File,
) -> Result<(), HypercoreError> {
    let tree_index = block_index
        .checked_mul(2)
        .ok_or_else(|| overflow("legacy block tree index"))?;
    let (offset, size) = legacy_byte_range(db, data_pointer, tree_index, roots)?;
    let size = usize::try_from(size).map_err(|_| HypercoreError::InvalidOperation {
        context: "Legacy block exceeds addressable memory".into(),
    })?;
    let mut block = vec![0u8; size];
    data.seek(SeekFrom::Start(offset))?;
    data.read_exact(&mut block)?;
    let mut batch = CorestoreBatch::default();
    batch.put_cf(db.cf()?, key_block(data_pointer, block_index), block);
    db.write(&batch)
}

fn contiguous_page_prefix(pages: &BTreeMap<u64, Vec<u8>>, length: u64) -> u64 {
    let mut index = 0u64;
    while index < length {
        let page_index = index / (BITFIELD_PAGE_BYTES * 8);
        let local = index % (BITFIELD_PAGE_BYTES * 8);
        let Some(page) = pages.get(&page_index) else {
            break;
        };
        let byte = page[(local / 8) as usize];
        if byte & (1u8 << (local & 7)) == 0 {
            break;
        }
        index += 1;
    }
    index
}

fn set_page_bit(pages: &mut BTreeMap<u64, Vec<u8>>, index: u64) {
    let page_index = index / (BITFIELD_PAGE_BYTES * 8);
    let local = index % (BITFIELD_PAGE_BYTES * 8);
    let page = pages
        .entry(page_index)
        .or_insert_with(|| vec![0u8; BITFIELD_PAGE_BYTES as usize]);
    page[(local / 8) as usize] |= 1u8 << (local & 7);
}

fn commit_legacy_core_version(
    db: &CorestoreDb,
    dkey: [u8; 32],
    record: &mut CoreRecord,
) -> Result<(), HypercoreError> {
    record.version = CORE_VERSION;
    let mut batch = CorestoreBatch::default();
    batch.put_cf(
        db.cf()?,
        key_core_by_dkey(&dkey),
        encode_core_record(record),
    );
    db.write(&batch)
}

fn gc_legacy_core_path(root: &Path, directory: &Path) {
    let _ = std::fs::remove_dir_all(directory);
    if let Some(parent) = directory.parent() {
        let _ = std::fs::remove_dir(parent);
    }
    if let Some(parent) = directory.parent().and_then(Path::parent) {
        let _ = std::fs::remove_dir(parent);
    }
    let _ = std::fs::remove_dir(root.join("cores"));
}

fn load_dependency_chain(
    reader: &dyn CorestoreReader,
    data_pointer: u64,
) -> Result<Vec<DependencyRecord>, HypercoreError> {
    let mut dependencies = Vec::new();
    let mut current = data_pointer;
    let mut seen = BTreeSet::new();
    loop {
        if !seen.insert(current) {
            return Err(corrupt_value("cyclic Corestore dependency chain"));
        }
        let Some(raw) = reader.get(&key_dependency(current))? else {
            break;
        };
        let dependency = decode_dependency(&raw)?;
        current = dependency.data_pointer;
        dependencies.push(dependency);
    }
    Ok(dependencies)
}

fn add_dependency(
    existing: &[DependencyRecord],
    dependency: Option<DependencyRecord>,
) -> Vec<DependencyRecord> {
    let mut dependencies = Vec::new();
    for current in existing {
        if let Some(dependency) = dependency
            && current.length > dependency.length
        {
            if current.data_pointer != dependency.data_pointer {
                dependencies.push(DependencyRecord {
                    data_pointer: current.data_pointer,
                    length: dependency.length,
                });
            }
            return dependencies;
        }
        dependencies.push(*current);
    }
    if let Some(dependency) = dependency
        && dependencies
            .last()
            .is_none_or(|current| current.data_pointer != dependency.data_pointer)
    {
        dependencies.push(dependency);
    }
    dependencies
}

fn set_dependency_head(
    existing: &[DependencyRecord],
    dependency: DependencyRecord,
) -> Vec<DependencyRecord> {
    for index in (0..existing.len()).rev() {
        if existing[index].data_pointer != dependency.data_pointer {
            continue;
        }
        if existing[index] == dependency && index + 1 == existing.len() {
            return existing.to_vec();
        }
        let mut next = existing[..=index].to_vec();
        next[index] = dependency;
        return next;
    }
    vec![dependency]
}

fn find_block_dependency(
    dependencies: &[DependencyRecord],
    index: u64,
) -> Option<DependencyRecord> {
    dependencies
        .iter()
        .copied()
        .find(|dependency| index < dependency.length)
}

fn find_tree_dependency(dependencies: &[DependencyRecord], index: u64) -> Option<DependencyRecord> {
    dependencies.iter().copied().find(|dependency| {
        dependency.length != 0
            && (dependency.length - 1)
                .checked_mul(2)
                .is_some_and(|limit| flat_tree::right_span(index) <= limit)
    })
}

fn read_auth(
    db: &dyn CorestoreReader,
    binding: &CoreBinding,
) -> Result<AuthRecord, HypercoreError> {
    let raw =
        db.get(&key_auth(binding.core_pointer))?
            .ok_or_else(|| HypercoreError::CorruptStorage {
                store: Store::Oplog,
                context: Some("Corestore auth record is missing".into()),
            })?;
    decode_auth(&raw)
}

fn read_head(
    db: &dyn CorestoreReader,
    binding: &CoreBinding,
) -> Result<Option<HeadRecord>, HypercoreError> {
    db.get(&key_head(binding.data_pointer))?
        .map(|v| decode_head(&v))
        .transpose()
}

fn read_hints(
    db: &dyn CorestoreReader,
    binding: &CoreBinding,
) -> Result<Option<HintsRecord>, HypercoreError> {
    db.get(&key_hints(binding.data_pointer))?
        .map(|v| decode_hints(&v))
        .transpose()
}

fn read_group(
    db: &dyn CorestoreReader,
    binding: &CoreBinding,
) -> Result<Option<GroupRecord>, HypercoreError> {
    db.get(&key_core_group(binding.core_pointer))?
        .map(|value| decode_group(&value))
        .transpose()
}

fn read_user_data(
    db: &dyn CorestoreReader,
    data: u64,
) -> Result<Vec<(String, Vec<u8>)>, HypercoreError> {
    let prefix = key_user_data_prefix(data);
    let mut rows = Vec::new();
    db.for_each_prefix(&prefix, &mut |key, value| {
        rows.push((decode_index_string_tail(key, prefix.len())?, value.to_vec()));
        Ok(())
    })?;
    Ok(rows)
}

fn read_pages(
    db: &dyn CorestoreReader,
    data: u64,
    mark: bool,
) -> Result<Vec<(u64, Vec<u8>)>, HypercoreError> {
    let prefix = if mark {
        key_mark_prefix(data)
    } else {
        key_bitfield_prefix(data)
    };
    let mut pages = Vec::new();
    db.for_each_prefix(&prefix, &mut |key, value| {
        let index = if mark {
            decode_index_uint_tail(key, prefix.len())?
        } else {
            let (index, kind) = decode_two_index_uints_tail(key, prefix.len())?;
            if kind != 0 {
                return Err(corrupt_key("unsupported bitfield page type"));
            }
            index
        };
        if value.len() != BITFIELD_PAGE_BYTES as usize {
            return Err(HypercoreError::CorruptStorage {
                store: if mark { Store::Mark } else { Store::Bitfield },
                context: Some(format!("Corestore page {index} has {} bytes", value.len())),
            });
        }
        pages.push((index, value.to_vec()));
        Ok(())
    })?;
    Ok(pages)
}

fn audit_tree_meta(
    db: &CorestoreDb,
    data_pointer: u64,
    index: u64,
) -> Result<Option<TreeMeta>, HypercoreError> {
    db.get(&key_tree(data_pointer, index))?
        .map(|raw| {
            let (encoded_index, node) = decode_tree_node(&raw)?;
            if encoded_index != index {
                return Err(HypercoreError::CorruptStorage {
                    store: Store::Tree,
                    context: Some("Corestore audit tree key/value index mismatch".into()),
                });
            }
            Ok(node)
        })
        .transpose()
}

fn audit_bad_tree(
    parent: TreeMeta,
    left_index: u64,
    left: Option<TreeMeta>,
    right_index: u64,
    right: Option<TreeMeta>,
) -> Result<bool, HypercoreError> {
    let (Some(left), Some(right)) = (left, right) else {
        return Ok(left.is_some() != right.is_some());
    };
    let left = Node::new(left_index, left.hash.to_vec(), left.size);
    let right = Node::new(right_index, right.hash.to_vec(), right.size);
    let length = left
        .length
        .checked_add(right.length)
        .ok_or_else(|| overflow("audit parent byte length"))?;
    Ok(parent.size != length || parent.hash.as_slice() != Hash::parent(&left, &right).as_bytes())
}

fn audit_bitfield_get(pages: &BTreeMap<u64, Vec<u8>>, index: u64) -> bool {
    let page_index = index / (BITFIELD_PAGE_BYTES * 8);
    let local = index % (BITFIELD_PAGE_BYTES * 8);
    pages.get(&page_index).is_some_and(|page| {
        page.get((local / 8) as usize)
            .is_some_and(|byte| byte & (1u8 << (local & 7)) != 0)
    })
}

fn audit_bitfield_set(
    pages: &mut BTreeMap<u64, Vec<u8>>,
    index: u64,
    value: bool,
) -> Result<(), HypercoreError> {
    let page_index = index / (BITFIELD_PAGE_BYTES * 8);
    let local = index % (BITFIELD_PAGE_BYTES * 8);
    let Some(page) = pages.get_mut(&page_index) else {
        if value {
            let mut page = vec![0; BITFIELD_PAGE_BYTES as usize];
            page[(local / 8) as usize] |= 1u8 << (local & 7);
            pages.insert(page_index, page);
        }
        return Ok(());
    };
    let byte =
        page.get_mut((local / 8) as usize)
            .ok_or_else(|| HypercoreError::CorruptStorage {
                store: Store::Bitfield,
                context: Some(format!(
                    "Corestore audit bitfield page {page_index} is short"
                )),
            })?;
    if value {
        *byte |= 1u8 << (local & 7);
    } else {
        *byte &= !(1u8 << (local & 7));
    }
    Ok(())
}

fn audit_set_bits(pages: &BTreeMap<u64, Vec<u8>>) -> Result<Vec<u64>, HypercoreError> {
    let mut bits = Vec::new();
    for (&page_index, page) in pages {
        if page.len() != BITFIELD_PAGE_BYTES as usize {
            return Err(HypercoreError::CorruptStorage {
                store: Store::Bitfield,
                context: Some(format!(
                    "Corestore audit bitfield page {page_index} has {} bytes",
                    page.len()
                )),
            });
        }
        let base = page_index
            .checked_mul(BITFIELD_PAGE_BYTES * 8)
            .ok_or_else(|| overflow("audit bitfield page base"))?;
        for (byte_index, byte) in page.iter().copied().enumerate() {
            if byte == 0 {
                continue;
            }
            for bit in 0..8u64 {
                if byte & (1u8 << bit) == 0 {
                    continue;
                }
                bits.push(
                    base.checked_add(byte_index as u64 * 8 + bit)
                        .ok_or_else(|| overflow("audit bitfield index"))?,
                );
            }
        }
    }
    Ok(bits)
}

fn ensure_group(
    db: &CorestoreDb,
    batch: &mut CorestoreBatch,
    cf: CorestoreCf,
    topic: [u8; 32],
    store_head: &mut StoreHead,
    store_head_dirty: &mut bool,
) -> Result<GroupRecord, HypercoreError> {
    if let Some(raw) = db.get(&key_group_by_topic(&topic))? {
        let mut r = CompactReader::new(&raw);
        let pointer = persisted_index_pointer(r.uint()?, "group topic pointer")?;
        r.finish()?;
        return Ok(GroupRecord {
            key: Some(topic),
            pointer,
        });
    }
    let pointer = store_head.groups;
    store_head.groups = advance_index_pointer(store_head.groups, "group pointer")?;
    *store_head_dirty = true;
    let mut value = CompactWriter::default();
    value.uint(pointer);
    batch.put_cf(cf, key_group_by_topic(&topic), value.finish());
    Ok(GroupRecord {
        key: Some(topic),
        pointer,
    })
}

fn overflow(what: &str) -> HypercoreError {
    HypercoreError::BadArgument {
        context: format!("Corestore {what} overflow"),
    }
}

fn advance_index_pointer(pointer: u64, what: &str) -> Result<u64, HypercoreError> {
    let next = pointer.checked_add(1).ok_or_else(|| overflow(what))?;
    if pointer > JS_MAX_SAFE_UINT || next > JS_MAX_SAFE_UINT {
        return Err(HypercoreError::BadArgument {
            context: format!("Corestore {what} exceeds JavaScript's maximum safe integer"),
        });
    }
    Ok(next)
}

fn persisted_index_pointer(pointer: u64, what: &str) -> Result<u64, HypercoreError> {
    if pointer > JS_MAX_SAFE_UINT {
        return Err(corrupt_value(&format!(
            "{what} exceeds JavaScript's maximum safe integer"
        )));
    }
    Ok(pointer)
}

fn hex_key(key: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for byte in key {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

// ---------------------------------------------------------------------------
// index-encoder keys. These are intentionally separate from compact-encoding:
// index-encoder uses sortable big-endian integer tails.

// Every production key component reaching this helper is bounded before use:
// persisted Corestore pointers pass through `persisted_index_pointer`, newly
// allocated pointers through `advance_index_pointer`, and Hypercore tree/block
// indexes through the public JavaScript-safe-index checks. Keep the panic as an
// internal corruption/invariant tripwire rather than silently emitting a key
// that index-encoder could not represent compatibly.
#[allow(clippy::panic)]
fn index_uint(out: &mut Vec<u8>, n: u64) {
    match n {
        0..=0xfb => out.push(n as u8),
        0xfc..=0xffff => {
            out.push(0xfc);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        0x1_0000..=0xffff_ffff => {
            out.push(0xfd);
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
        _ if n <= JS_MAX_SAFE_UINT => {
            out.push(0xfe);
            out.extend_from_slice(&((n >> 32) as u32).to_be_bytes());
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
        _ => panic!("index-encoder integer exceeds JavaScript safe integer"),
    }
}

fn index_infinity(out: &mut Vec<u8>) {
    out.push(0xff);
}

fn index_string(out: &mut Vec<u8>, value: &str) {
    out.push(0);
    for byte in value.as_bytes() {
        if *byte == 0 {
            out.extend_from_slice(&[0, 2]);
        } else {
            out.push(*byte);
        }
    }
    out.extend_from_slice(&[0, 1]);
}

fn decode_index_uint_tail(key: &[u8], offset: usize) -> Result<u64, HypercoreError> {
    let mut i = offset;
    let value = decode_index_uint_at(key, &mut i)?;
    if i != key.len() {
        return Err(corrupt_key("trailing bytes after integer"));
    }
    Ok(value)
}

fn decode_two_index_uints_tail(key: &[u8], offset: usize) -> Result<(u64, u64), HypercoreError> {
    let mut i = offset;
    let first = decode_index_uint_at(key, &mut i)?;
    let second = decode_index_uint_at(key, &mut i)?;
    if i != key.len() {
        return Err(corrupt_key("trailing bytes after integer pair"));
    }
    Ok((first, second))
}

fn decode_index_uint_at(key: &[u8], i: &mut usize) -> Result<u64, HypercoreError> {
    let first = *key.get(*i).ok_or_else(|| corrupt_key("missing integer"))?;
    *i += 1;
    match first {
        0..=0xfb => Ok(first as u64),
        0xfc => Ok(u16::from_be_bytes(take_key::<2>(key, i)?) as u64),
        0xfd => Ok(u32::from_be_bytes(take_key::<4>(key, i)?) as u64),
        0xfe => {
            let hi = u32::from_be_bytes(take_key::<4>(key, i)?) as u64;
            let lo = u32::from_be_bytes(take_key::<4>(key, i)?) as u64;
            let value = (hi << 32) | lo;
            if value > JS_MAX_SAFE_UINT {
                return Err(corrupt_key("integer exceeds JavaScript safe integer"));
            }
            Ok(value)
        }
        0xff => Err(corrupt_key("unexpected infinity")),
    }
}

fn decode_index_string_tail(key: &[u8], offset: usize) -> Result<String, HypercoreError> {
    let mut i = offset;
    if key.get(i) != Some(&0) {
        return Err(corrupt_key("missing string marker"));
    }
    i += 1;
    let mut out = Vec::new();
    loop {
        let byte = *key
            .get(i)
            .ok_or_else(|| corrupt_key("unterminated string"))?;
        i += 1;
        if byte != 0 {
            out.push(byte);
            continue;
        }
        match key.get(i).copied() {
            Some(1) => {
                i += 1;
                break;
            }
            Some(2) => {
                i += 1;
                out.push(0);
            }
            _ => return Err(corrupt_key("invalid string escape")),
        }
    }
    if i != key.len() {
        return Err(corrupt_key("trailing bytes after string"));
    }
    String::from_utf8(out).map_err(|_| corrupt_key("user-data key is not UTF-8"))
}

fn take_key<const N: usize>(key: &[u8], i: &mut usize) -> Result<[u8; N], HypercoreError> {
    let end = i
        .checked_add(N)
        .ok_or_else(|| corrupt_key("key offset overflow"))?;
    let bytes = key
        .get(*i..end)
        .ok_or_else(|| corrupt_key("short integer"))?;
    *i = end;
    let mut out = [0u8; N];
    out.copy_from_slice(bytes);
    Ok(out)
}

fn corrupt_key(context: &str) -> HypercoreError {
    HypercoreError::CorruptStorage {
        store: Store::Oplog,
        context: Some(format!("Invalid Corestore key: {context}")),
    }
}

fn key_store_head() -> Vec<u8> {
    key_parts(&[TL_HEAD])
}
fn key_core_by_dkey(dkey: &[u8; 32]) -> Vec<u8> {
    let mut k = key_parts(&[TL_CORE_BY_DKEY]);
    k.extend_from_slice(dkey);
    k
}
fn key_core_by_alias(alias: &CoreAlias) -> Vec<u8> {
    let mut key = key_parts(&[TL_CORE_BY_ALIAS]);
    key.extend_from_slice(&alias.namespace);
    index_string(&mut key, &alias.name);
    key
}
fn key_core_by_alias_prefix(namespace: &[u8; 32]) -> Vec<u8> {
    let mut key = key_parts(&[TL_CORE_BY_ALIAS]);
    key.extend_from_slice(namespace);
    key
}
fn key_auth(core: u64) -> Vec<u8> {
    key_parts(&[TL_CORE, core, CORE_AUTH])
}
fn key_core_sessions(core: u64) -> Vec<u8> {
    key_parts(&[TL_CORE, core, CORE_SESSIONS])
}
fn key_core_group(core: u64) -> Vec<u8> {
    key_parts(&[TL_CORE, core, CORE_GROUP])
}
fn key_head(data: u64) -> Vec<u8> {
    key_parts(&[TL_DATA, data, DATA_HEAD])
}
fn key_dependency(data: u64) -> Vec<u8> {
    key_parts(&[TL_DATA, data, DATA_DEPENDENCY])
}
fn key_hints(data: u64) -> Vec<u8> {
    key_parts(&[TL_DATA, data, DATA_HINTS])
}
fn key_block(data: u64, index: u64) -> Vec<u8> {
    key_parts(&[TL_DATA, data, DATA_BLOCK, index])
}
fn key_block_prefix(data: u64) -> Vec<u8> {
    key_parts(&[TL_DATA, data, DATA_BLOCK])
}
fn key_block_infinity(data: u64) -> Vec<u8> {
    let mut k = key_block_prefix(data);
    index_infinity(&mut k);
    k
}
fn key_tree(data: u64, index: u64) -> Vec<u8> {
    key_parts(&[TL_DATA, data, DATA_TREE, index])
}
fn key_tree_prefix(data: u64) -> Vec<u8> {
    key_parts(&[TL_DATA, data, DATA_TREE])
}
fn key_tree_infinity(data: u64) -> Vec<u8> {
    let mut k = key_tree_prefix(data);
    index_infinity(&mut k);
    k
}
fn key_bitfield(data: u64, index: u64) -> Vec<u8> {
    let mut key = key_parts(&[TL_DATA, data, DATA_BITFIELD, index]);
    index_uint(&mut key, 0);
    key
}
fn key_bitfield_prefix(data: u64) -> Vec<u8> {
    key_parts(&[TL_DATA, data, DATA_BITFIELD])
}
fn key_bitfield_infinity(data: u64) -> Vec<u8> {
    let mut key = key_bitfield_prefix(data);
    index_infinity(&mut key);
    index_uint(&mut key, 0);
    key
}
fn key_mark(data: u64, index: u64) -> Vec<u8> {
    key_parts(&[TL_DATA, data, DATA_MARK, index])
}
fn key_mark_prefix(data: u64) -> Vec<u8> {
    key_parts(&[TL_DATA, data, DATA_MARK])
}
fn key_mark_infinity(data: u64) -> Vec<u8> {
    let mut k = key_mark_prefix(data);
    index_infinity(&mut k);
    k
}
fn key_user_data(data: u64, name: &str) -> Vec<u8> {
    let mut key = key_parts(&[TL_DATA, data, DATA_USER_DATA]);
    index_string(&mut key, name);
    key
}
fn key_user_data_prefix(data: u64) -> Vec<u8> {
    key_parts(&[TL_DATA, data, DATA_USER_DATA])
}
fn key_group_by_topic(topic: &[u8; 32]) -> Vec<u8> {
    let mut k = key_parts(&[TL_GROUP_BY_TOPIC]);
    k.extend_from_slice(topic);
    k
}
fn key_group_entry(group: u64, timestamp: u64, core: u64) -> Vec<u8> {
    let mut key = key_parts(&[TL_GROUP, group]);
    key.extend_from_slice(&timestamp.to_be_bytes());
    index_uint(&mut key, core);
    key
}
fn key_parts(parts: &[u64]) -> Vec<u8> {
    let mut key = Vec::with_capacity(parts.len() * 2);
    for part in parts {
        index_uint(&mut key, *part);
    }
    key
}

// ---------------------------------------------------------------------------
// compact-encoding values.

#[derive(Default)]
struct CompactWriter(Vec<u8>);
impl CompactWriter {
    fn uint(&mut self, n: u64) {
        match n {
            0..=0xfc => self.0.push(n as u8),
            0xfd..=0xffff => {
                self.0.push(0xfd);
                self.0.extend_from_slice(&(n as u16).to_le_bytes());
            }
            0x1_0000..=0xffff_ffff => {
                self.0.push(0xfe);
                self.0.extend_from_slice(&(n as u32).to_le_bytes());
            }
            _ => {
                self.0.push(0xff);
                self.0.extend_from_slice(&n.to_le_bytes());
            }
        }
    }
    fn fixed32(&mut self, value: &[u8; 32]) {
        self.0.extend_from_slice(value);
    }
    fn buffer(&mut self, value: &[u8]) {
        self.uint(value.len() as u64);
        self.0.extend_from_slice(value);
    }
    fn optional_buffer(&mut self, value: Option<&[u8]>) {
        self.buffer(value.unwrap_or_default());
    }
    fn uint64(&mut self, value: u64) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }
    fn finish(self) -> Vec<u8> {
        self.0
    }
}

struct CompactReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}
impl<'a> CompactReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }
    fn uint(&mut self) -> Result<u64, HypercoreError> {
        let tag = self.byte()?;
        match tag {
            0..=0xfc => Ok(tag as u64),
            0xfd => Ok(u16::from_le_bytes(self.take::<2>()?) as u64),
            0xfe => Ok(u32::from_le_bytes(self.take::<4>()?) as u64),
            0xff => Ok(u64::from_le_bytes(self.take::<8>()?)),
        }
    }
    fn fixed32(&mut self) -> Result<[u8; 32], HypercoreError> {
        self.take::<32>()
    }
    fn buffer_slice(&mut self) -> Result<&'a [u8], HypercoreError> {
        let len = usize::try_from(self.uint()?).map_err(|_| corrupt_value("buffer length"))?;
        self.slice(len)
    }
    fn buffer(&mut self) -> Result<Vec<u8>, HypercoreError> {
        Ok(self.buffer_slice()?.to_vec())
    }
    fn optional_buffer(&mut self) -> Result<Option<Vec<u8>>, HypercoreError> {
        let value = self.buffer()?;
        Ok((!value.is_empty()).then_some(value))
    }
    fn uint64(&mut self) -> Result<u64, HypercoreError> {
        Ok(u64::from_le_bytes(self.take::<8>()?))
    }
    fn byte(&mut self) -> Result<u8, HypercoreError> {
        let b = *self
            .bytes
            .get(self.pos)
            .ok_or_else(|| corrupt_value("unexpected end"))?;
        self.pos += 1;
        Ok(b)
    }
    fn take<const N: usize>(&mut self) -> Result<[u8; N], HypercoreError> {
        let end = self
            .pos
            .checked_add(N)
            .ok_or_else(|| corrupt_value("offset overflow"))?;
        let bytes = self
            .bytes
            .get(self.pos..end)
            .ok_or_else(|| corrupt_value("unexpected end"))?;
        self.pos = end;
        let mut out = [0u8; N];
        out.copy_from_slice(bytes);
        Ok(out)
    }
    fn slice(&mut self, len: usize) -> Result<&'a [u8], HypercoreError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| corrupt_value("slice overflow"))?;
        let bytes = self
            .bytes
            .get(self.pos..end)
            .ok_or_else(|| corrupt_value("short framed value"))?;
        self.pos = end;
        Ok(bytes)
    }
    fn finish(&self) -> Result<(), HypercoreError> {
        if self.pos == self.bytes.len() {
            Ok(())
        } else {
            Err(corrupt_value("trailing bytes"))
        }
    }
}

fn encode_sessions(sessions: &[SessionRecord]) -> Vec<u8> {
    let mut w = CompactWriter::default();
    w.uint(sessions.len() as u64);
    for session in sessions {
        w.buffer(session.name.as_bytes());
        w.uint(session.data_pointer);
    }
    w.finish()
}

fn decode_sessions(raw: &[u8]) -> Result<Vec<SessionRecord>, HypercoreError> {
    let mut r = CompactReader::new(raw);
    let count = usize::try_from(r.uint()?).map_err(|_| corrupt_value("session count"))?;
    if count > raw.len() {
        return Err(corrupt_value("session count exceeds encoded value"));
    }
    let mut sessions = Vec::with_capacity(count);
    for _ in 0..count {
        let name = std::str::from_utf8(r.buffer_slice()?)
            .map_err(|_| corrupt_value("session name is not UTF-8"))?
            .to_owned();
        sessions.push(SessionRecord {
            name,
            data_pointer: persisted_index_pointer(r.uint()?, "session data pointer")?,
        });
    }
    r.finish()?;
    Ok(sessions)
}

fn encode_dependency(dependency: DependencyRecord) -> Vec<u8> {
    let mut w = CompactWriter::default();
    w.uint(dependency.data_pointer);
    w.uint(dependency.length);
    w.finish()
}

fn decode_dependency(raw: &[u8]) -> Result<DependencyRecord, HypercoreError> {
    let mut r = CompactReader::new(raw);
    let dependency = DependencyRecord {
        data_pointer: persisted_index_pointer(r.uint()?, "dependency data pointer")?,
        length: r.uint()?,
    };
    r.finish()?;
    Ok(dependency)
}

fn corrupt_value(context: &str) -> HypercoreError {
    HypercoreError::CorruptStorage {
        store: Store::Oplog,
        context: Some(format!("Invalid Corestore value: {context}")),
    }
}

fn encode_store_head(head: &StoreHead) -> Vec<u8> {
    let mut w = CompactWriter::default();
    w.uint(SCHEMA_VERSION);
    w.uint(head.cores);
    w.uint(head.datas);
    w.uint(head.groups);
    let flags =
        u64::from(head.seed.is_some()) | (u64::from(head.default_discovery_key.is_some()) << 1);
    w.uint(flags);
    if let Some(seed) = &head.seed {
        w.fixed32(seed);
    }
    if let Some(key) = &head.default_discovery_key {
        w.fixed32(key);
    }
    w.finish()
}

fn decode_store_head(raw: &[u8]) -> Result<StoreHead, HypercoreError> {
    let mut r = CompactReader::new(raw);
    let version = r.uint()?;
    match version {
        1 => {
            // @corestore/head-v1. The public @corestore/head decoder maps this
            // shape to a logical v2 head, and v1 migration is implicit on the
            // next write.
            let flags = r.uint()?;
            let (cores, datas) = if flags & 1 != 0 {
                (
                    persisted_index_pointer(r.uint()?, "store core pointer")?,
                    persisted_index_pointer(r.uint()?, "store data pointer")?,
                )
            } else {
                (0, 0)
            };
            let seed = if flags & 2 != 0 {
                Some(r.fixed32()?)
            } else {
                None
            };
            let default_discovery_key = if flags & 4 != 0 {
                Some(r.fixed32()?)
            } else {
                None
            };
            r.finish()?;
            Ok(StoreHead {
                version: SCHEMA_VERSION,
                cores,
                datas,
                groups: 0,
                seed,
                default_discovery_key,
            })
        }
        SCHEMA_VERSION => {
            let cores = persisted_index_pointer(r.uint()?, "store core pointer")?;
            let datas = persisted_index_pointer(r.uint()?, "store data pointer")?;
            let groups = persisted_index_pointer(r.uint()?, "store group pointer")?;
            let flags = r.uint()?;
            let seed = if flags & 1 != 0 {
                Some(r.fixed32()?)
            } else {
                None
            };
            let default_discovery_key = if flags & 2 != 0 {
                Some(r.fixed32()?)
            } else {
                None
            };
            r.finish()?;
            Ok(StoreHead {
                version,
                cores,
                datas,
                groups,
                seed,
                default_discovery_key,
            })
        }
        version => Ok(StoreHead {
            version,
            ..StoreHead::default()
        }),
    }
}

fn encode_core_record(core: &CoreRecord) -> Vec<u8> {
    let mut w = CompactWriter::default();
    w.uint(core.version);
    w.uint(core.core_pointer);
    w.uint(core.data_pointer);
    w.uint(u64::from(core.alias.is_some()));
    if let Some(alias) = &core.alias {
        w.buffer(alias.name.as_bytes());
        w.fixed32(&alias.namespace);
    }
    w.finish()
}

fn decode_core_record(raw: &[u8]) -> Result<CoreRecord, HypercoreError> {
    let mut r = CompactReader::new(raw);
    let version = r.uint()?;
    let core_pointer = persisted_index_pointer(r.uint()?, "core record pointer")?;
    let data_pointer = persisted_index_pointer(r.uint()?, "core record data pointer")?;
    let flags = r.uint()?;
    if flags & !1 != 0 {
        return Err(corrupt_value("unknown Corestore core flags"));
    }
    let alias = if flags & 1 != 0 {
        let name = std::str::from_utf8(r.buffer_slice()?)
            .map_err(|_| corrupt_value("core alias name is not UTF-8"))?
            .to_owned();
        Some(CoreAlias {
            name,
            namespace: r.fixed32()?,
        })
    } else {
        None
    };
    r.finish()?;
    Ok(CoreRecord {
        version,
        core_pointer,
        data_pointer,
        alias,
    })
}

fn encode_auth(auth: &AuthRecord) -> Result<Vec<u8>, HypercoreError> {
    let mut w = CompactWriter::default();
    w.fixed32(&auth.key);
    w.fixed32(&auth.discovery_key);
    let flags = u64::from(auth.manifest.is_some())
        | (u64::from(auth.key_pair.is_some()) << 1)
        | (u64::from(auth.encryption_key.is_some()) << 2);
    w.uint(flags);
    if let Some(manifest) = &auth.manifest {
        let mut bytes = vec![0u8; manifest.encoded_size()?];
        let rest = manifest.encode(&mut bytes)?;
        debug_assert!(rest.is_empty());
        w.buffer(&bytes); // c.frame
    }
    if let Some(key_pair) = &auth.key_pair {
        let mut bytes = vec![0u8; key_pair.encoded_size()?];
        let rest = key_pair.encode(&mut bytes)?;
        debug_assert!(rest.is_empty());
        w.0.extend_from_slice(&bytes);
    }
    if let Some(key) = &auth.encryption_key {
        w.buffer(key);
    }
    Ok(w.finish())
}

fn decode_auth(raw: &[u8]) -> Result<AuthRecord, HypercoreError> {
    let mut r = CompactReader::new(raw);
    let key = r.fixed32()?;
    let discovery_key = r.fixed32()?;
    let flags = r.uint()?;
    let manifest = if flags & 1 != 0 {
        let framed = r.buffer_slice()?;
        let (manifest, rest) = Manifest::decode(framed)?;
        if !rest.is_empty() {
            return Err(corrupt_value("trailing manifest frame bytes"));
        }
        Some(manifest)
    } else {
        None
    };
    let key_pair = if flags & 2 != 0 {
        let start = r.pos;
        let (key_pair, rest) = PartialKeypair::decode(&raw[start..])?;
        let consumed = raw[start..].len() - rest.len();
        r.pos += consumed;
        Some(key_pair)
    } else {
        None
    };
    let encryption_key = if flags & 4 != 0 {
        Some(r.buffer()?)
    } else {
        None
    };
    r.finish()?;
    Ok(AuthRecord {
        key,
        discovery_key,
        manifest,
        key_pair,
        encryption_key,
    })
}

fn encode_head(head: &HeadRecord) -> Vec<u8> {
    let mut w = CompactWriter::default();
    w.uint(head.fork);
    w.uint(head.length);
    w.fixed32(&head.root_hash);
    w.optional_buffer(head.signature.as_deref());
    w.uint(u64::from(head.timestamp != 0));
    if head.timestamp != 0 {
        w.uint64(head.timestamp);
    }
    w.finish()
}

fn decode_head(raw: &[u8]) -> Result<HeadRecord, HypercoreError> {
    let mut r = CompactReader::new(raw);
    let fork = r.uint()?;
    let length = r.uint()?;
    let root_hash = r.fixed32()?;
    let signature = r.optional_buffer()?;
    let flags = if r.pos < raw.len() { r.uint()? } else { 0 };
    let timestamp = if flags & 1 != 0 { r.uint64()? } else { 0 };
    r.finish()?;
    Ok(HeadRecord {
        fork,
        length,
        root_hash,
        signature,
        timestamp,
    })
}

fn encode_hints(hints: &HintsRecord) -> Vec<u8> {
    let mut w = CompactWriter::default();
    let flags = u64::from(hints.contiguous_length != 0)
        | (u64::from(hints.remote_contiguous_length != 0) << 1)
        | (u64::from(hints.recovering != 0) << 2);
    w.uint(flags);
    if hints.contiguous_length != 0 {
        w.uint(hints.contiguous_length);
    }
    if hints.remote_contiguous_length != 0 {
        w.uint(hints.remote_contiguous_length);
    }
    if hints.recovering != 0 {
        w.uint(hints.recovering);
    }
    w.finish()
}

fn decode_hints(raw: &[u8]) -> Result<HintsRecord, HypercoreError> {
    let mut r = CompactReader::new(raw);
    let flags = r.uint()?;
    let contiguous_length = if flags & 1 != 0 { r.uint()? } else { 0 };
    let remote_contiguous_length = if flags & 2 != 0 { r.uint()? } else { 0 };
    let recovering = if flags & 4 != 0 { r.uint()? } else { 0 };
    r.finish()?;
    Ok(HintsRecord {
        contiguous_length,
        remote_contiguous_length,
        recovering,
    })
}

fn encode_tree_node(index: u64, node: &TreeMeta) -> Vec<u8> {
    let mut w = CompactWriter::default();
    w.uint(index);
    w.uint(node.size);
    w.fixed32(&node.hash);
    w.finish()
}

fn decode_tree_node(raw: &[u8]) -> Result<(u64, TreeMeta), HypercoreError> {
    let mut r = CompactReader::new(raw);
    let index = r.uint()?;
    let size = r.uint()?;
    let hash = r.fixed32()?;
    r.finish()?;
    Ok((index, TreeMeta { size, hash }))
}

fn encode_group(group: &GroupRecord) -> Vec<u8> {
    let mut w = CompactWriter::default();
    let flags = u64::from(group.key.is_some()) | (u64::from(group.pointer != 0) << 1);
    w.uint(flags);
    if let Some(key) = &group.key {
        w.fixed32(key);
    }
    if group.pointer != 0 {
        w.uint(group.pointer);
    }
    w.finish()
}

fn decode_group(raw: &[u8]) -> Result<GroupRecord, HypercoreError> {
    let mut r = CompactReader::new(raw);
    let flags = r.uint()?;
    let key = if flags & 1 != 0 {
        Some(r.fixed32()?)
    } else {
        None
    };
    let pointer = if flags & 2 != 0 {
        persisted_index_pointer(r.uint()?, "group pointer")?
    } else {
        0
    };
    r.finish()?;
    Ok(GroupRecord { key, pointer })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HypercoreBuilder;

    #[derive(Debug)]
    struct EmptyCorestoreReader;

    impl CorestoreReader for EmptyCorestoreReader {
        fn get(&self, _key: &[u8]) -> Result<Option<Vec<u8>>, HypercoreError> {
            Ok(None)
        }

        fn scan_prefix(&self, _prefix: &[u8]) -> Result<CorestoreRows, HypercoreError> {
            Ok(Vec::new())
        }
    }

    #[derive(Debug)]
    struct StaticCorestoreReader(BTreeMap<Vec<u8>, Vec<u8>>);

    impl CorestoreReader for StaticCorestoreReader {
        fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, HypercoreError> {
            Ok(self.0.get(key).cloned())
        }

        fn scan_prefix(&self, prefix: &[u8]) -> Result<CorestoreRows, HypercoreError> {
            Ok(self
                .0
                .iter()
                .filter(|(key, _)| key.starts_with(prefix))
                .map(|(key, value)| {
                    (
                        key.clone().into_boxed_slice(),
                        value.clone().into_boxed_slice(),
                    )
                })
                .collect())
        }
    }

    #[test]
    fn corestore_namespace_derivation_matches_holepunch_vector() {
        assert_eq!(
            derive_corestore_namespace([0; 32], b"app").unwrap(),
            [
                0xa8, 0xc7, 0x00, 0xf2, 0x2d, 0xe9, 0x33, 0x41, 0x62, 0xce, 0xa2, 0xd3, 0xe1, 0x2d,
                0xee, 0x09, 0xef, 0xfb, 0x48, 0x97, 0x20, 0x74, 0x3f, 0x6e, 0x49, 0x8a, 0x3c, 0x16,
                0xe9, 0x81, 0x4d, 0x8a,
            ]
        );
    }

    #[test]
    fn corestore_suspend_blocks_io_until_resume() {
        let directory = tempfile::tempdir().unwrap();
        let handle = CorestoreHandle::open(directory.path()).unwrap();
        let seed = [0x6a; 32];
        handle.set_seed(seed, true).unwrap();

        handle.suspend().unwrap();
        handle.suspend().unwrap();
        assert!(handle.is_suspended());

        let waiting = handle.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let _ = tx.send(waiting.seed());
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(50))
                .is_err()
        );

        handle.resume().unwrap();
        handle.resume().unwrap();
        assert!(!handle.is_suspended());
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(2))
                .unwrap()
                .unwrap(),
            Some(seed)
        );
        worker.join().unwrap();
    }

    #[test]
    fn corestore_named_keypair_derivation_matches_holepunch_vector() {
        let directory = tempfile::tempdir().unwrap();
        let handle = CorestoreHandle::open(directory.path()).unwrap();
        handle.set_seed([0x11; 32], true).unwrap();
        let pair = handle.create_key_pair([0; 32], b"alpha").unwrap();
        assert_eq!(
            pair.public.to_bytes(),
            [
                0x78, 0x76, 0x0b, 0xfd, 0x42, 0x92, 0xa0, 0xb1, 0x77, 0x7d, 0xea, 0x34, 0x64, 0xb6,
                0x24, 0x23, 0x80, 0xce, 0xb9, 0x95, 0xf5, 0x6a, 0xf3, 0x3f, 0x0c, 0x90, 0xd3, 0x39,
                0x23, 0x2c, 0x22, 0x41,
            ]
        );
    }

    #[tokio::test]
    async fn corestore_alias_roundtrip_updates_both_indexes() {
        let directory = tempfile::tempdir().unwrap();
        let handle = CorestoreHandle::open(directory.path()).unwrap();
        let storage = Storage::new_corestore(&handle, None).await.unwrap();
        let mut core = HypercoreBuilder::new(storage).build().await.unwrap();
        let discovery_key = core.discovery_key();
        core.flush().await.unwrap();
        handle
            .set_alias([0x22; 32], "main", discovery_key, false)
            .unwrap();
        assert_eq!(
            handle.get_alias([0x22; 32], "main").unwrap(),
            Some(discovery_key)
        );
        assert_eq!(
            handle.list_namespace([0x22; 32]).unwrap(),
            vec![discovery_key]
        );
        let record = read_core_record(handle.inner.as_ref(), &discovery_key)
            .unwrap()
            .unwrap();
        assert_eq!(
            record.alias,
            Some(CoreAlias {
                name: "main".into(),
                namespace: [0x22; 32],
            })
        );
        core.close().await.unwrap();
    }

    #[test]
    fn corestore_batch_clone_shares_ops_until_mutation() {
        let mut original = CorestoreBatch::default();
        Arc::make_mut(&mut original.ops).push(CorestoreOp::Put(
            Arc::from(&b"key"[..]),
            Arc::from(&b"value"[..]),
        ));
        let snapshot = original.clone();
        assert!(Arc::ptr_eq(&original.ops, &snapshot.ops));

        Arc::make_mut(&mut original.ops).push(CorestoreOp::Delete(Arc::from(&b"key"[..])));
        assert!(!Arc::ptr_eq(&original.ops, &snapshot.ops));
        assert_eq!(snapshot.ops.len(), 1);
        assert_eq!(original.ops.len(), 2);
    }

    #[test]
    fn overlay_prefix_iteration_preserves_operation_order() {
        let base = StaticCorestoreReader(BTreeMap::from([
            (b"aa".to_vec(), b"base-a".to_vec()),
            (b"ab".to_vec(), b"base-b".to_vec()),
            (b"ac".to_vec(), b"base-c".to_vec()),
            (b"ba".to_vec(), b"outside".to_vec()),
        ]));
        let overlay = CorestoreOverlayReader::new(Arc::new(base));
        let owner = overlay.allocate_owner();
        overlay.replace_staged(
            owner,
            CorestoreBatch {
                ops: Arc::new(vec![
                    CorestoreOp::Put(Arc::from(&b"aa"[..]), Arc::from(&b"staged-a"[..])),
                    CorestoreOp::DeleteRange(Arc::from(&b"ab"[..]), Arc::from(&b"ad"[..])),
                    CorestoreOp::Put(Arc::from(&b"ac"[..]), Arc::from(&b"restored-c"[..])),
                ]),
            },
        );
        overlay.append(
            owner,
            CorestoreBatch {
                ops: Arc::new(vec![
                    CorestoreOp::Put(Arc::from(&b"ab"[..]), Arc::from(&b"direct-b"[..])),
                    CorestoreOp::Delete(Arc::from(&b"aa"[..])),
                    CorestoreOp::Put(Arc::from(&b"ad"[..]), Arc::from(&b"direct-d"[..])),
                ]),
            },
        );

        let mut streamed = Vec::new();
        overlay
            .for_each_prefix(b"a", &mut |key, value| {
                streamed.push((key.to_vec(), value.to_vec()));
                Ok(())
            })
            .unwrap();
        assert_eq!(
            streamed,
            vec![
                (b"ab".to_vec(), b"direct-b".to_vec()),
                (b"ac".to_vec(), b"restored-c".to_vec()),
                (b"ad".to_vec(), b"direct-d".to_vec()),
            ]
        );

        let collected = overlay
            .scan_prefix(b"a")
            .unwrap()
            .into_iter()
            .map(|(key, value)| (key.into_vec(), value.into_vec()))
            .collect::<Vec<_>>();
        assert_eq!(collected, streamed);
    }

    #[test]
    fn overlay_prefix_iteration_applies_ranges_starting_before_prefix() {
        let base = StaticCorestoreReader(BTreeMap::from([
            (b"b0".to_vec(), b"zero".to_vec()),
            (b"b1".to_vec(), b"one".to_vec()),
        ]));
        let overlay = CorestoreOverlayReader::new(Arc::new(base));
        let owner = overlay.allocate_owner();
        overlay.append(
            owner,
            CorestoreBatch {
                ops: Arc::new(vec![CorestoreOp::DeleteRange(
                    Arc::from(&b"a9"[..]),
                    Arc::from(&b"b1"[..]),
                )]),
            },
        );

        let mut streamed = Vec::new();
        overlay
            .for_each_prefix(b"b", &mut |key, value| {
                streamed.push((key.to_vec(), value.to_vec()));
                Ok(())
            })
            .unwrap();
        assert_eq!(streamed, vec![(b"b1".to_vec(), b"one".to_vec())]);
    }

    #[test]
    fn overlay_staged_refresh_preserves_direct_suffix() {
        let overlay = CorestoreOverlayReader::new(Arc::new(EmptyCorestoreReader));
        let owner = overlay.allocate_owner();
        overlay.replace_staged(
            owner,
            CorestoreBatch {
                ops: Arc::new(vec![CorestoreOp::Put(
                    Arc::from(&b"staged"[..]),
                    Arc::from(&b"old"[..]),
                )]),
            },
        );
        overlay.append(
            owner,
            CorestoreBatch {
                ops: Arc::new(vec![CorestoreOp::Put(
                    Arc::from(&b"direct"[..]),
                    Arc::from(&b"kept"[..]),
                )]),
            },
        );
        let frozen = overlay.frozen(Arc::new(EmptyCorestoreReader));
        overlay.replace_staged(
            owner,
            CorestoreBatch {
                ops: Arc::new(vec![CorestoreOp::Put(
                    Arc::from(&b"staged"[..]),
                    Arc::from(&b"new"[..]),
                )]),
            },
        );

        assert_eq!(
            overlay.get(b"staged").unwrap().as_deref(),
            Some(&b"new"[..])
        );
        assert_eq!(
            overlay.get(b"direct").unwrap().as_deref(),
            Some(&b"kept"[..])
        );
        assert_eq!(frozen.get(b"staged").unwrap().as_deref(), Some(&b"old"[..]));
        assert_eq!(
            frozen.get(b"direct").unwrap().as_deref(),
            Some(&b"kept"[..])
        );
    }

    #[test]
    fn oversized_legacy_oplog_is_rejected_before_reading() {
        let directory = tempfile::tempdir().unwrap();
        let oplog = File::create(directory.path().join("oplog")).unwrap();
        oplog.set_len(LEGACY_OPLOG_MAX_BYTES + 1).unwrap();
        let error = read_legacy_oplog(directory.path()).unwrap_err();
        assert!(matches!(
            error,
            HypercoreError::CorruptStorage {
                store: Store::Oplog,
                ..
            }
        ));
    }

    #[test]
    fn oversized_legacy_external_header_is_rejected_before_reading() {
        let directory = tempfile::tempdir().unwrap();
        File::create(directory.path().join("oplog")).unwrap();
        let header = File::create(directory.path().join("header")).unwrap();
        header.set_len(MAX_EXTERNAL_HEADER_BYTES + 1).unwrap();
        let error = read_legacy_oplog(directory.path()).unwrap_err();
        assert!(matches!(
            error,
            HypercoreError::CorruptStorage {
                store: Store::Header,
                ..
            }
        ));
    }

    #[test]
    fn failed_device_file_initialization_removes_created_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("CORESTORE");
        let config = CorestoreConfig {
            id: Some("x".repeat(MAX_DEVICE_FILE_BYTES as usize)),
            ..CorestoreConfig::default()
        };

        let error = CorestoreDeviceFile::open(directory.path(), &config).unwrap_err();
        assert!(matches!(error, HypercoreError::InvalidOperation { .. }));
        assert!(!path.exists());
    }

    #[test]
    fn oversized_device_file_is_rejected_before_reading() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("CORESTORE");
        let file = File::create(&path).unwrap();
        file.set_len(MAX_DEVICE_FILE_BYTES + 1).unwrap();
        drop(file);

        let error =
            CorestoreDeviceFile::open(directory.path(), &CorestoreConfig::default()).unwrap_err();
        assert!(matches!(error, HypercoreError::InvalidOperation { .. }));
    }

    #[test]
    fn oversized_session_count_is_rejected_before_allocation() {
        let mut writer = CompactWriter::default();
        writer.uint(u64::MAX);
        let error = decode_sessions(&writer.finish()).unwrap_err();
        assert!(matches!(
            error,
            HypercoreError::CorruptStorage {
                store: Store::Oplog,
                ..
            }
        ));
    }

    #[test]
    fn contiguous_page_prefix_stops_at_first_missing_bit() {
        let mut pages = BTreeMap::new();
        for index in 0..10 {
            set_page_bit(&mut pages, index);
        }
        assert_eq!(contiguous_page_prefix(&pages, 20), 10);
        set_page_bit(&mut pages, 10);
        assert_eq!(contiguous_page_prefix(&pages, 11), 11);
        assert_eq!(contiguous_page_prefix(&BTreeMap::new(), 100), 0);
    }

    #[test]
    fn allocation_free_full_roots_match_flat_tree() {
        for block_count in 0u64..=4096 {
            let mut expected = Vec::new();
            flat_tree::full_roots(block_count * 2, &mut expected);
            let mut actual = Vec::new();
            for_each_full_root(block_count, |root| {
                actual.push(root);
                Ok(())
            })
            .unwrap();
            assert_eq!(actual, expected, "block count {block_count}");
        }
    }

    #[test]
    fn direct_block_offset_descent_matches_linear_search() {
        let reader = EmptyCorestoreReader;
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;

        for case in 0..4096 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let block_count = 1 + (seed as usize & 31);
            let tree = CorestoreTreeView::new(None);
            let mut sizes = Vec::with_capacity(block_count);
            {
                let mut tree = lock_unpoison(&tree);
                for index in 0..block_count {
                    seed = seed
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let size = (seed >> 60) & 7;
                    sizes.push(size);
                    tree.insert(
                        index as u64 * 2,
                        TreeMeta {
                            size,
                            hash: [0; 32],
                        },
                    );
                }
            }

            let total: u64 = sizes.iter().sum();
            for offset in 0..=total {
                let actual = tree_block_span_for_offset_lazy(
                    &reader,
                    0,
                    &[],
                    &tree,
                    block_count as u64,
                    offset,
                )
                .unwrap();

                let mut start = 0u64;
                let mut expected = None;
                for (index, &size) in sizes.iter().enumerate() {
                    let end = start + size;
                    if size != 0 && offset >= start && offset < end {
                        expected = Some((index as u64, start, size));
                        break;
                    }
                    start = end;
                }
                assert_eq!(
                    actual, expected,
                    "case {case}, offset {offset}, sizes {sizes:?}"
                );
            }
        }
    }

    #[test]
    fn data_span_stream_matches_packed_block_offsets() {
        let sizes = [3u64, 0, 5, 2, 11, 0, 1, 7, 4, 9, 0, 6];
        let tree = CorestoreTreeView::new(None);
        {
            let mut tree = lock_unpoison(&tree);
            for (index, size) in sizes.into_iter().enumerate() {
                tree.insert(
                    index as u64 * 2,
                    TreeMeta {
                        size,
                        hash: [0; 32],
                    },
                );
            }
        }
        let reader = EmptyCorestoreReader;
        let total: u64 = sizes.iter().sum();

        for start in 0..total {
            for length in 1..=13 {
                let end = start.saturating_add(length).min(total);
                let mut actual = Vec::new();
                for_each_data_span_lazy(
                    &reader,
                    0,
                    &[],
                    &tree,
                    sizes.len() as u64,
                    start,
                    end,
                    |index, block_start, size| {
                        actual.push((index, block_start, size));
                        Ok(())
                    },
                )
                .unwrap();

                let mut expected = Vec::new();
                let mut block_start = 0u64;
                for (index, size) in sizes.into_iter().enumerate() {
                    let block_end = block_start + size;
                    if size != 0 && block_start < end && block_end > start {
                        expected.push((index as u64, block_start, size));
                    }
                    block_start = block_end;
                }
                assert_eq!(actual, expected, "range {start}..{end}");
            }
        }
    }

    #[test]
    fn data_overlay_checkpoint_restores_length_and_patches() {
        let mut overlay = DataOverlay::new(10);
        overlay.push(DataPatch::Write {
            offset: 2,
            data: vec![1, 2, 3].into(),
        });
        let checkpoint = overlay.checkpoint();
        overlay.push(DataPatch::Zero { start: 0, end: 10 });
        overlay.len = 4;
        overlay.restore(checkpoint);

        assert_eq!(overlay.len, 10);
        assert_eq!(overlay.patches.len(), 1);
        let mut bytes = vec![0; 5];
        overlay.apply(0, &mut bytes);
        assert_eq!(bytes, vec![0, 0, 1, 2, 3]);
    }

    #[test]
    fn data_overlay_detects_ranges_fully_shadowed_from_rocksdb() {
        let mut overlay = DataOverlay::new(20);
        overlay.push(DataPatch::Write {
            offset: 4,
            data: vec![1; 4].into(),
        });
        overlay.push(DataPatch::Zero { start: 8, end: 12 });
        assert!(overlay.covers(4, 12));
        assert!(!overlay.covers(3, 12));
        assert!(!overlay.covers(4, 13));
    }

    #[test]
    fn data_overlay_index_matches_patch_replay() {
        fn replay(patches: &[DataPatch], offset: u64, bytes: &mut [u8]) {
            let end = offset.saturating_add(bytes.len() as u64);
            for patch in patches {
                match patch {
                    DataPatch::Write {
                        offset: patch_start,
                        data,
                    } => {
                        let patch_end = patch_start.saturating_add(data.len() as u64);
                        let start = offset.max(*patch_start);
                        let stop = end.min(patch_end);
                        if start < stop {
                            let dst = (start - offset) as usize;
                            let src = (start - patch_start) as usize;
                            let amount = (stop - start) as usize;
                            bytes[dst..dst + amount].copy_from_slice(&data[src..src + amount]);
                        }
                    }
                    DataPatch::Zero {
                        start: patch_start,
                        end: patch_end,
                    } => {
                        let start = offset.max(*patch_start);
                        let stop = end.min(*patch_end);
                        if start < stop {
                            let dst = (start - offset) as usize;
                            let amount = (stop - start) as usize;
                            bytes[dst..dst + amount].fill(0);
                        }
                    }
                    DataPatch::Discarded => {}
                }
            }
        }

        fn replay_covers(patches: &[DataPatch], start: u64, end: u64) -> bool {
            if start >= end {
                return true;
            }
            let mut cursor = start;
            while cursor < end {
                let mut covered_to = cursor;
                for patch in patches {
                    let Some((patch_start, patch_end)) = DataOverlay::patch_range(patch) else {
                        continue;
                    };
                    if patch_start <= cursor && patch_end > covered_to {
                        covered_to = patch_end;
                    }
                }
                if covered_to == cursor {
                    return false;
                }
                cursor = covered_to.min(end);
            }
            true
        }

        let mut seed = 0x6a09_e667_f3bc_c909u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut overlay = DataOverlay::new(128);
        let mut reference = Vec::new();

        for step in 0..2_000 {
            let start = next() % 128;
            let len = next() % 33;
            let end = start.saturating_add(len).min(128);
            let patch = if next() & 1 == 0 {
                DataPatch::Zero { start, end }
            } else {
                let data = (0..(end - start))
                    .map(|_| next() as u8)
                    .collect::<Vec<_>>()
                    .into_boxed_slice();
                DataPatch::Write {
                    offset: start,
                    data: data.into(),
                }
            };
            reference.push(patch.clone());
            overlay.push(patch);

            for _ in 0..8 {
                let read_start = next() % 128;
                let read_end = read_start.saturating_add(next() % 33).min(128);
                let mut expected = vec![0x5a; (read_end - read_start) as usize];
                let mut actual = expected.clone();
                replay(&reference, read_start, &mut expected);
                overlay.apply(read_start, &mut actual);
                assert_eq!(actual, expected, "apply mismatch at step {step}");
                assert_eq!(
                    overlay.covers(read_start, read_end),
                    replay_covers(&reference, read_start, read_end),
                    "coverage mismatch at step {step}"
                );
            }
        }
    }

    #[test]
    fn data_overlay_reclaims_fully_shadowed_write_payloads() {
        let mut overlay = DataOverlay::new(16);
        overlay.push(DataPatch::Write {
            offset: 0,
            data: vec![1; 16].into(),
        });
        overlay.push(DataPatch::Write {
            offset: 0,
            data: vec![2; 16].into(),
        });

        assert!(matches!(overlay.patches[0], DataPatch::Discarded));
        let mut bytes = vec![0; 16];
        overlay.apply(0, &mut bytes);
        assert_eq!(bytes, vec![2; 16]);
    }

    #[test]
    fn data_overlay_keeps_pretransaction_payloads_for_rollback() {
        let mut overlay = DataOverlay::new(16);
        overlay.push(DataPatch::Write {
            offset: 0,
            data: vec![1; 16].into(),
        });
        let checkpoint = overlay.checkpoint();
        overlay.push(DataPatch::Write {
            offset: 0,
            data: vec![2; 16].into(),
        });

        assert!(matches!(overlay.patches[0], DataPatch::Write { .. }));
        overlay.restore(checkpoint);
        let mut bytes = vec![0; 16];
        overlay.apply(0, &mut bytes);
        assert_eq!(bytes, vec![1; 16]);
    }

    #[test]
    fn data_overlay_read_snapshot_is_stable_after_mutation() {
        let mut overlay = DataOverlay::new(8);
        overlay.push(DataPatch::Write {
            offset: 2,
            data: vec![1, 2, 3, 4].into(),
        });
        let snapshot = overlay.read_snapshot(0, 8).unwrap();

        overlay.push(DataPatch::Zero { start: 0, end: 8 });
        let mut bytes = vec![9; 8];
        snapshot.apply(0, &mut bytes);

        assert_eq!(bytes, vec![9, 9, 1, 2, 3, 4, 9, 9]);
        assert!(snapshot.covers(2, 6));
        assert!(!snapshot.covers(0, 8));

        let partial = overlay.read_snapshot(2, 6).unwrap();
        assert!(partial.covers(0, 8));
    }

    #[test]
    fn data_overlay_read_reports_stale_visible_patch_instead_of_panicking() {
        let mut overlay = DataOverlay::new(8);
        overlay.patches.push(DataPatch::Discarded);
        overlay.segments.insert(0, (4, 0));
        overlay.coverage.insert(0, 4);

        let error = overlay.read_snapshot(0, 4).unwrap_err();
        assert!(matches!(error, RandomAccessError::IO { .. }));
    }

    #[test]
    fn data_overlay_native_commit_advances_synthetic_packed_length() {
        let mut overlay = DataOverlay::new(4);
        overlay.push(DataPatch::Write {
            offset: 4,
            data: vec![1, 2, 3].into(),
        });
        overlay.commit(7);

        assert_eq!(overlay.base_len, 7);
        assert_eq!(overlay.len, 7);
        assert!(overlay.patches.is_empty());
    }

    #[test]
    fn index_uint_matches_index_encoder_boundaries() {
        let cases = [
            (0, vec![0]),
            (0xfb, vec![0xfb]),
            (0xfc, vec![0xfc, 0, 0xfc]),
            (0xffff, vec![0xfc, 0xff, 0xff]),
            (0x1_0000, vec![0xfd, 0, 1, 0, 0]),
            (0xffff_ffff, vec![0xfd, 0xff, 0xff, 0xff, 0xff]),
            (0x1_0000_0000, vec![0xfe, 0, 0, 0, 1, 0, 0, 0, 0]),
        ];
        for (value, expected) in cases {
            let mut encoded = Vec::new();
            index_uint(&mut encoded, value);
            assert_eq!(encoded, expected);
        }
    }

    #[test]
    fn persisted_index_keys_reject_unsafe_javascript_integers() {
        let value = JS_MAX_SAFE_UINT + 1;
        let mut encoded = vec![0xfe];
        encoded.extend_from_slice(&((value >> 32) as u32).to_be_bytes());
        encoded.extend_from_slice(&(value as u32).to_be_bytes());
        assert!(decode_index_uint_tail(&encoded, 0).is_err());
    }

    #[test]
    fn store_head_rejects_unsafe_persisted_pointers() {
        let mut writer = CompactWriter::default();
        writer.uint(SCHEMA_VERSION);
        writer.uint(JS_MAX_SAFE_UINT + 1);
        writer.uint(0);
        writer.uint(0);
        writer.uint(0);
        assert!(decode_store_head(&writer.finish()).is_err());
    }

    #[test]
    fn pointer_allocation_stops_before_index_encoder_would_panic() {
        assert_eq!(
            advance_index_pointer(JS_MAX_SAFE_UINT - 1, "test").unwrap(),
            JS_MAX_SAFE_UINT
        );
        assert!(advance_index_pointer(JS_MAX_SAFE_UINT, "test").is_err());
    }

    #[test]
    fn store_head_v2_round_trip() {
        let head = StoreHead {
            version: 2,
            cores: 3,
            datas: 4,
            groups: 2,
            seed: Some([7; 32]),
            default_discovery_key: Some([9; 32]),
        };
        let encoded = encode_store_head(&head);
        let decoded = decode_store_head(&encoded).unwrap();
        assert_eq!(decoded.version, 2);
        assert_eq!(decoded.cores, 3);
        assert_eq!(decoded.datas, 4);
        assert_eq!(decoded.groups, 2);
        assert_eq!(decoded.seed, Some([7; 32]));
        assert_eq!(decoded.default_discovery_key, Some([9; 32]));
        assert_eq!(
            encoded,
            [vec![2, 3, 4, 2, 3], vec![7; 32], vec![9; 32]].concat(),
            "fixture generated by hypercore-storage 3.2.0 hyperschema",
        );
    }

    #[test]
    fn store_head_v1_is_logically_mapped_to_v2() {
        // Generated by hypercore-storage 3.2.0 @corestore/head for a v1 head.
        let encoded = [vec![1, 7, 3, 4], vec![7; 32], vec![9; 32]].concat();
        let decoded = decode_store_head(&encoded).unwrap();
        assert_eq!(decoded.version, 2);
        assert_eq!(decoded.cores, 3);
        assert_eq!(decoded.datas, 4);
        assert_eq!(decoded.groups, 0);
        assert_eq!(decoded.seed, Some([7; 32]));
        assert_eq!(decoded.default_discovery_key, Some([9; 32]));
    }

    #[test]
    fn core_alias_encoding_matches_hypercore_storage_fixture() {
        let record = CoreRecord {
            version: 1,
            core_pointer: 1,
            data_pointer: 5,
            alias: Some(CoreAlias {
                name: "alpha".into(),
                namespace: [3; 32],
            }),
        };
        let encoded = encode_core_record(&record);
        assert_eq!(
            encoded,
            [vec![1, 1, 5, 1, 5], b"alpha".to_vec(), vec![3; 32]].concat(),
        );
        assert_eq!(decode_core_record(&encoded).unwrap().alias, record.alias);
        assert_eq!(
            key_core_by_alias(record.alias.as_ref().unwrap()),
            [
                vec![2],
                vec![3; 32],
                vec![0, b'a', b'l', b'p', b'h', b'a', 0, 1]
            ]
            .concat(),
        );
    }

    #[test]
    fn user_data_index_string_handles_zero() {
        let value = "a\0b";
        let key = key_user_data(4, value);
        let prefix = key_user_data_prefix(4);
        assert_eq!(decode_index_string_tail(&key, prefix.len()).unwrap(), value);
    }

    #[test]
    fn keys_match_hypercore_storage_index_encoder_fixtures() {
        assert_eq!(key_store_head(), vec![0]);
        assert_eq!(key_core_by_dkey(&[9; 32]), [vec![1], vec![9; 32]].concat());
        assert_eq!(key_auth(1), vec![3, 1, 0]);
        assert_eq!(key_core_sessions(1), vec![3, 1, 1]);
        assert_eq!(key_head(5), vec![4, 5, 0]);
        assert_eq!(key_block(5, 70_000), vec![4, 5, 3, 0xfd, 0, 1, 0x11, 0x70]);
        assert_eq!(key_tree(5, 70_000), vec![4, 5, 4, 0xfd, 0, 1, 0x11, 0x70]);
        assert_eq!(key_bitfield(5, 2), vec![4, 5, 5, 2, 0]);
        assert_eq!(
            key_user_data(5, "a\0b"),
            vec![4, 5, 6, 0, b'a', 0, 2, b'b', 0, 1]
        );
        assert_eq!(
            key_group_entry(2, 123_456_789, 1),
            vec![6, 2, 0, 0, 0, 0, 7, 0x5b, 0xcd, 0x15, 1],
        );
    }

    #[test]
    fn sessions_match_hypercore_storage_hyperschema_fixture() {
        // Generated with hypercore-storage 3.2.0 for:
        // [{ name: "alpha", dataPointer: 7 }, { name: "β", dataPointer: 300 }]
        let encoded = [
            0x02, 0x05, b'a', b'l', b'p', b'h', b'a', 0x07, 0x02, 0xce, 0xb2, 0xfd, 0x2c, 0x01,
        ];
        assert_eq!(
            decode_sessions(&encoded).unwrap(),
            vec![
                SessionRecord {
                    name: "alpha".into(),
                    data_pointer: 7
                },
                SessionRecord {
                    name: "β".into(),
                    data_pointer: 300
                },
            ],
        );
    }

    #[async_std::test]
    async fn native_purge_removes_core_and_default_mapping() {
        let directory = tempfile::tempdir().unwrap();
        let handle = CorestoreHandle::open(directory.path()).unwrap();
        let storage = open_storage(&handle, None).await.unwrap();
        let mut core = HypercoreBuilder::new(storage).build().await.unwrap();
        core.append(b"persisted").await.unwrap();
        let discovery_key = core.discovery_key();
        assert_eq!(handle.default_discovery_key().unwrap(), Some(discovery_key));

        core.purge().await.unwrap();
        assert_eq!(handle.default_discovery_key().unwrap(), None);
        assert!(open_storage(&handle, Some(discovery_key)).await.is_err());
    }

    #[async_std::test]
    async fn public_audit_repairs_missing_block_bit_like_javascript() {
        let directory = tempfile::tempdir().unwrap();
        let handle = CorestoreHandle::open(directory.path()).unwrap();
        let storage = open_storage(&handle, None).await.unwrap();
        let mut core = HypercoreBuilder::new(storage).build().await.unwrap();
        core.append(b"persisted").await.unwrap();
        core.flush().await.unwrap();
        let discovery_key = core.discovery_key();
        let binding = lookup_core(handle.inner.as_ref(), discovery_key)
            .unwrap()
            .unwrap();

        let mut batch = CorestoreBatch::default();
        batch.delete_cf(
            handle.inner.cf().unwrap(),
            key_block(binding.data_pointer, 0),
        );
        handle.inner.write(&batch).unwrap();

        let stats = handle
            .audit_core_data(
                discovery_key,
                CorestoreDataAuditOptions {
                    tree: false,
                    blocks: false,
                    bitfield: true,
                    dry_run: false,
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(stats.dropped_bits, 1);
        assert_eq!(stats.bits, 0);
        let pages = read_pages(handle.inner.as_ref(), binding.data_pointer, false)
            .unwrap()
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        assert!(!audit_bitfield_get(&pages, 0));
    }

    #[async_std::test]
    async fn public_audit_drops_bad_block_hash_like_javascript() {
        let directory = tempfile::tempdir().unwrap();
        let handle = CorestoreHandle::open(directory.path()).unwrap();
        let storage = open_storage(&handle, None).await.unwrap();
        let mut core = HypercoreBuilder::new(storage).build().await.unwrap();
        core.append(b"persisted").await.unwrap();
        core.flush().await.unwrap();
        let discovery_key = core.discovery_key();
        let binding = lookup_core(handle.inner.as_ref(), discovery_key)
            .unwrap()
            .unwrap();

        let mut batch = CorestoreBatch::default();
        batch.put_cf(
            handle.inner.cf().unwrap(),
            key_block(binding.data_pointer, 0),
            b"corrupt",
        );
        handle.inner.write(&batch).unwrap();

        let stats = handle
            .audit_core_data(
                discovery_key,
                CorestoreDataAuditOptions {
                    tree: false,
                    blocks: true,
                    bitfield: false,
                    dry_run: false,
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(stats.dropped_blocks, 1);
        assert_eq!(stats.blocks, 0);
        assert!(
            handle
                .inner
                .get(&key_block(binding.data_pointer, 0))
                .unwrap()
                .is_none()
        );
    }

    #[async_std::test]
    async fn public_audit_missing_root_deletes_stored_core_like_javascript() {
        let directory = tempfile::tempdir().unwrap();
        let handle = CorestoreHandle::open(directory.path()).unwrap();
        let storage = open_storage(&handle, None).await.unwrap();
        let mut core = HypercoreBuilder::new(storage).build().await.unwrap();
        core.append(b"persisted").await.unwrap();
        core.flush().await.unwrap();
        let discovery_key = core.discovery_key();
        let binding = lookup_core(handle.inner.as_ref(), discovery_key)
            .unwrap()
            .unwrap();
        core.close().await.unwrap();

        let mut batch = CorestoreBatch::default();
        batch.delete_cf(
            handle.inner.cf().unwrap(),
            key_tree(binding.data_pointer, 0),
        );
        handle.inner.write(&batch).unwrap();

        let result = handle
            .audit_core_data(
                discovery_key,
                CorestoreDataAuditOptions {
                    tree: true,
                    blocks: false,
                    bitfield: false,
                    dry_run: false,
                },
            )
            .unwrap();
        assert!(result.is_none());
        assert!(!handle.has_core(discovery_key, false).unwrap());
    }

    #[async_std::test]
    async fn native_snapshot_isolated_from_later_mutation() {
        let directory = tempfile::tempdir().unwrap();
        let handle = CorestoreHandle::open(directory.path()).unwrap();
        let storage = open_storage(&handle, None).await.unwrap();
        let mut core = HypercoreBuilder::new(storage).build().await.unwrap();
        core.append(b"before").await.unwrap();

        let mut snapshot = core.snapshot().await.unwrap();
        core.append(b"after").await.unwrap();

        assert_eq!(snapshot.length(), 1);
        assert_eq!(
            snapshot.get(0).await.unwrap().as_deref(),
            Some(&b"before"[..])
        );
        assert!(snapshot.compact().await.is_err());
    }

    #[test]
    fn explicit_root_storage_close_rejects_stale_handles_and_reopens_path() {
        let directory = tempfile::tempdir().unwrap();
        let handle = CorestoreHandle::open(directory.path()).unwrap();
        let stale = handle.clone();
        let primary_key = handle.primary_key().unwrap();

        handle.close().unwrap();
        assert!(handle.is_closed());
        assert!(stale.is_closed());
        assert!(stale.seed().is_err());

        // Keep `stale` alive while reopening. The process-wide registry must not
        // resurrect the allocation whose native DB and DeviceFile were closed.
        let reopened = CorestoreHandle::open(directory.path()).unwrap();
        assert!(!reopened.is_closed());
        assert!(!Arc::ptr_eq(&stale.inner, &reopened.inner));
        assert_eq!(reopened.primary_key().unwrap(), primary_key);
        reopened.close().unwrap();
    }

    #[test]
    fn explicit_root_storage_close_stops_snapshot_worker_before_db_drop() {
        let directory = tempfile::tempdir().unwrap();
        let handle = CorestoreHandle::open(directory.path()).unwrap();
        handle.primary_key().unwrap();
        let snapshot = CorestoreSnapshotReader::new(&handle.inner).unwrap();

        assert!(snapshot.get(&key_store_head()).unwrap().is_some());
        handle.close().unwrap();
        assert!(snapshot.get(&key_store_head()).is_err());
    }

    #[test]
    fn tree_cache_write_generation_transition_serializes_with_cache_state() {
        let cache = CorestoreTreeCache::new(8, 0);
        let state = lock_unpoison(&cache.state);
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let worker_cache = Arc::clone(&cache);
        let worker_barrier = Arc::clone(&barrier);
        let worker = std::thread::spawn(move || {
            worker_barrier.wait();
            let guard = worker_cache.begin_write();
            entered_tx.send(worker_cache.generation()).unwrap();
            release_rx.recv().unwrap();
            drop(guard);
        });

        barrier.wait();
        // The writer cannot flip the generation while a lookup/insert owns state.
        assert_eq!(cache.generation(), 0);
        assert!(matches!(
            entered_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        drop(state);

        let odd = entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(odd & 1, 1);
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        assert_eq!(cache.generation() & 1, 0);
        cache.destroy();
    }

    #[test]
    fn tree_cache_matches_xache_two_generation_max_size_semantics() {
        let cache = CorestoreTreeCache::new(2, 0);
        let a = vec![1];
        let b = vec![2];
        let c = vec![3];
        let node = TreeMeta {
            size: 1,
            hash: [7; 32],
        };
        let generation = cache.generation();

        cache.insert(a.clone(), node, generation);
        cache.insert(b.clone(), node, generation);
        // Hitting maxSize rotates latest -> oldest instead of evicting one LRU entry.
        assert_eq!(cache.len(), 2);

        // Xache promotes an oldest hit back into latest.
        assert!(cache.get(&a, generation).is_some());
        cache.insert(c.clone(), node, generation);

        // The next size rotation discards the untouched old generation (`b`) while
        // preserving the promoted `a` and newly inserted `c`.
        assert!(cache.get(&b, generation).is_none());
        assert!(cache.get(&a, generation).is_some());
        assert!(cache.get(&c, generation).is_some());
        cache.destroy();
    }

    #[test]
    fn tree_cache_matches_xache_max_age_rotation_state_machine() {
        let cache = CorestoreTreeCache::new(1, 0);
        let key = vec![1];
        let node = TreeMeta {
            size: 1,
            hash: [9; 32],
        };
        let generation = cache.generation();

        // maxSize=1 immediately performs Xache's explicit _gc(), setting _gced.
        cache.insert(key.clone(), node, generation);
        assert!(cache.get(&key, generation).is_some());

        // The first timer tick after an explicit GC only clears _gced.
        cache.gc_auto();
        assert!(cache.get(&key, generation).is_some());

        // With no intervening size GC, the next tick rotates again. Promotion above
        // kept the key in latest, so it survives this rotation as oldest.
        cache.gc_auto();
        assert!(cache.get(&key, generation).is_some());

        // One more untouched rotation drops it.
        cache.gc_auto();
        cache.gc_auto();
        assert!(cache.get(&key, generation).is_none());
        cache.destroy();
    }

    #[test]
    fn tree_cache_max_age_worker_expires_unpromoted_entries() {
        let cache = CorestoreTreeCache::new(64, 9);
        let key = vec![4];
        let node = TreeMeta {
            size: 1,
            hash: [4; 32],
        };
        let generation = cache.generation();
        cache.insert(key, node, generation);

        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while cache.len() != 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(cache.len(), 0);
        cache.destroy();
    }

    #[test]
    fn values_match_hypercore_storage_hyperschema_fixtures() {
        assert_eq!(
            encode_core_record(&CoreRecord {
                version: 2,
                core_pointer: 1,
                data_pointer: 5,
                alias: None
            }),
            vec![2, 1, 5, 0],
        );

        let auth = AuthRecord {
            key: [1; 32],
            discovery_key: [2; 32],
            manifest: None,
            key_pair: None,
            encryption_key: None,
        };
        assert_eq!(
            encode_auth(&auth).unwrap(),
            [vec![1; 32], vec![2; 32], vec![0]].concat(),
        );

        let tree = TreeMeta {
            size: 70_000,
            hash: [0xaa; 32],
        };
        assert_eq!(
            encode_tree_node(7, &tree),
            [vec![7, 0xfe, 0x70, 0x11, 1, 0], vec![0xaa; 32]].concat(),
        );

        let group = GroupRecord {
            key: Some([3; 32]),
            pointer: 0,
        };
        assert_eq!(encode_group(&group), [vec![1], vec![3; 32]].concat());

        let head = HeadRecord {
            fork: 2,
            length: 5,
            root_hash: [4; 32],
            signature: Some(vec![1, 2, 3]),
            timestamp: 123_456_789,
        };
        assert_eq!(
            encode_head(&head),
            [
                vec![2, 5],
                vec![4; 32],
                vec![3, 1, 2, 3, 1, 0x15, 0xcd, 0x5b, 0x07, 0, 0, 0, 0],
            ]
            .concat(),
        );

        assert_eq!(
            encode_hints(&HintsRecord {
                contiguous_length: 5,
                remote_contiguous_length: 7,
                recovering: 9,
            }),
            vec![7, 5, 7, 9],
        );
    }
}
