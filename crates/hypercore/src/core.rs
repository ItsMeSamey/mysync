//! Hypercore's main abstraction. Exposes an append-only, secure log structure.
use compact_encoding::CompactEncoding;
use futures::future::Either;
#[cfg(feature = "shared-core")]
use std::sync::{
    Mutex as StdMutex, Weak,
    atomic::{AtomicU64, Ordering},
};
use std::{any::Any, fmt::Debug, future::Future, pin::Pin, sync::Arc};
use tracing::instrument;

#[cfg(feature = "cache")]
use crate::common::cache::CacheOptions;
use crate::{
    bitfield::Bitfield,
    common::{BitfieldUpdate, HypercoreError, NodeByteRange, StoreInfo, ValuelessProof},
    crypto::{
        DefaultEncryption, Manifest, MultiSignature, PartialKeypair, PartialSignature, Verifier,
        generate_signing_key,
    },
    data::BlockStore,
    oplog::{Header, HeaderTree, MAX_OPLOG_ENTRIES_BYTE_SIZE, Oplog},
    storage::Storage,
    tree::{LogicalSeekResult, MAX_TREE_INDEX, MerkleTree, MerkleTreeChangeset},
};

#[cfg(feature = "replication")]
use crate::{common::StoreInfoInstruction, tree::ReorgBatch};

use crate::messages::{Proof, RequestBlock, RequestSeek, RequestUpgrade, WireData};

/// Hypercore JS warns/rejects individual blocks above this size by default.
pub const MAX_SUGGESTED_BLOCK_SIZE: usize = 15 * 1024 * 1024;

/// Opaque application-owned cache object attached to the underlying Hypercore Core.
///
/// Hypercore JS stores `globalCache` without interpreting it. Rust keeps the same
/// ownership model while allowing callers to recover their concrete type safely.
#[derive(Clone)]
pub struct GlobalCache(Arc<dyn Any + Send + Sync + 'static>);

impl Debug for GlobalCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GlobalCache").finish_non_exhaustive()
    }
}

impl GlobalCache {
    /// Wrap an application cache value for attachment to a Hypercore Core.
    pub fn new<T>(value: T) -> Self
    where
        T: Any + Send + Sync + 'static,
    {
        Self(Arc::new(value))
    }

    /// Recover the concrete cache value when its type matches `T`.
    pub fn downcast_ref<T>(&self) -> Option<&T>
    where
        T: Any + Send + Sync + 'static,
    {
        self.0.downcast_ref::<T>()
    }

    /// Return whether two handles refer to the same opaque cache object.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

pub(crate) struct PreopenFuture(
    Pin<Box<dyn Future<Output = Result<(), HypercoreError>> + Send + 'static>>,
);

impl Debug for PreopenFuture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreopenFuture").finish_non_exhaustive()
    }
}

impl PreopenFuture {
    pub(crate) fn new<Fut>(future: Fut) -> Self
    where
        Fut: Future<Output = Result<(), HypercoreError>> + Send + 'static,
    {
        Self(Box::pin(future))
    }

    async fn run(self) -> Result<(), HypercoreError> {
        self.0.await
    }
}

/// Options controlling an append operation.
#[derive(Debug, Default)]
pub struct AppendOptions<'a> {
    /// Refuse an append that would grow the core beyond this block length.
    pub max_length: Option<u64>,
    /// Use an externally produced Hypercore tree signature instead of signing locally.
    pub signature: Option<&'a [u8]>,
    /// Override the local signing key for this append.
    pub key_pair: Option<&'a PartialKeypair>,
    /// Bypass the public writable guard and allow an unsigned local append.
    ///
    /// This is Hypercore JS's advanced `writable: true` option. It does not make
    /// the core cryptographically writable and the resulting head has no signature.
    pub writable: bool,
}

/// Options controlling a truncation operation.
#[derive(Debug, Default)]
pub struct TruncateOptions<'a> {
    /// Fork identifier. Defaults to the current fork plus one.
    pub fork: Option<u64>,
    /// Use an externally produced Hypercore tree signature instead of signing locally.
    pub signature: Option<&'a [u8]>,
    /// Override the local signing key for this truncation.
    pub key_pair: Option<&'a PartialKeypair>,
}

/// Result of clearing local block data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClearOutcome {
    /// Number of locally-present blocks removed.
    pub blocks: u64,
}

/// Authenticated Merkle-tree batch returned by fully-remote proof verification.
///
/// This is the Rust representation of Hypercore JS `MerkleTreeBatch` for the
/// fields that are observable after `verifyFullyRemote()`.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedTree {
    /// Authenticated block length.
    pub length: u64,
    /// Common ancestor length carried by the proof.
    pub ancestors: u64,
    /// Authenticated byte length.
    pub byte_length: u64,
    /// Authenticated fork.
    pub fork: u64,
    /// Merkle roots for the authenticated tree.
    pub roots: Vec<hypercore_schema::Node>,
    /// Merkle nodes supplied or derived by the proof.
    pub nodes: Vec<hypercore_schema::Node>,
    /// Encoded Hypercore signature/multisignature.
    pub signature: Option<Vec<u8>>,
    /// Whether the proof upgraded the tree head.
    pub upgraded: bool,
}

impl From<&MerkleTreeChangeset> for VerifiedTree {
    fn from(value: &MerkleTreeChangeset) -> Self {
        Self {
            length: value.length,
            ancestors: value.ancestors,
            byte_length: value.byte_length,
            fork: value.fork,
            roots: value.roots.clone(),
            nodes: value.nodes.clone(),
            signature: value.signature.as_deref().map(<[u8]>::to_vec),
            upgraded: value.upgraded,
        }
    }
}

#[derive(Debug)]
pub(crate) struct HypercoreOptions {
    pub(crate) key: Option<[u8; 32]>,
    pub(crate) key_pair: Option<PartialKeypair>,
    pub(crate) manifest: Option<Manifest>,
    pub(crate) compat: Option<bool>,
    pub(crate) legacy: bool,
    pub(crate) writable: bool,
    pub(crate) encryption_key: Option<[u8; 32]>,
    pub(crate) encryption_is_block_key: bool,
    pub(crate) open: bool,
    pub(crate) overwrite: bool,
    pub(crate) force: bool,
    pub(crate) wait: bool,
    pub(crate) timeout_ms: u64,
    pub(crate) active: Option<bool>,
    pub(crate) weak: bool,
    pub(crate) group: Option<[u8; 32]>,
    pub(crate) user_data: Vec<(String, Vec<u8>)>,
    pub(crate) global_cache: Option<GlobalCache>,
    pub(crate) preopen: Option<PreopenFuture>,
    #[cfg(feature = "shared-core")]
    pub(crate) ongc: Option<crate::replication::SessionGcHook>,
    pub(crate) eager_upgrade: bool,
    pub(crate) allow_fork: bool,
    #[cfg(feature = "shared-core")]
    pub(crate) small_wants: Option<bool>,
    pub(crate) allow_push: bool,
    pub(crate) push_only: bool,
    pub(crate) always_latest_block: bool,
    pub(crate) not_downloading_linger_ms: Option<u64>,
    pub(crate) min_inflight: usize,
    pub(crate) max_inflight: usize,
    pub(crate) compatibility_profile: CompatibilityProfile,
    #[cfg(feature = "cache")]
    pub(crate) node_cache_options: Option<CacheOptions>,
}

impl HypercoreOptions {
    pub(crate) fn new() -> Self {
        Self {
            key: None,
            key_pair: None,
            manifest: None,
            compat: None,
            legacy: false,
            writable: true,
            encryption_key: None,
            encryption_is_block_key: false,
            open: false,
            overwrite: false,
            force: false,
            wait: true,
            timeout_ms: 0,
            active: None,
            weak: false,
            group: None,
            user_data: Vec::new(),
            global_cache: None,
            preopen: None,
            #[cfg(feature = "shared-core")]
            ongc: None,
            eager_upgrade: true,
            allow_fork: true,
            #[cfg(feature = "shared-core")]
            small_wants: None,
            allow_push: false,
            push_only: false,
            always_latest_block: false,
            not_downloading_linger_ms: None,
            min_inflight: 16,
            max_inflight: 512,
            compatibility_profile: CompatibilityProfile::Js11_35_4Strict,
            #[cfg(feature = "cache")]
            node_cache_options: None,
        }
    }
}

/// Behavioral compatibility profile for observable Hypercore quirks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompatibilityProfile {
    /// Reproduce observable Hypercore JS 11.35.4 behavior, excluding explicitly
    /// documented upstream defects. This is the default compatibility target.
    #[default]
    Js11_35_4Strict,
    /// Previous pinned spelling retained for source compatibility. Hypercore
    /// 11.35.4 adds session-constructor group installation; callers selecting
    /// this legacy spelling retain the same historical quirk profile otherwise.
    Js11_35_3Strict,
    /// Older pinned spelling retained for source compatibility. Hypercore 11.35.3
    /// only changed mark-write serialization, which Rust already enforces.
    Js11_35_2Strict,
    /// Legacy spelling retained for source compatibility. It has exactly the
    /// same observable quirk profile as the current strict target.
    Js11_35_1Strict,
    /// Keep corrected Rust behavior where the pinned JS release has a known bug.
    Corrected,
}

impl CompatibilityProfile {
    pub(crate) const fn js_11_35_2_strict(self) -> bool {
        matches!(
            self,
            Self::Js11_35_4Strict
                | Self::Js11_35_3Strict
                | Self::Js11_35_2Strict
                | Self::Js11_35_1Strict
        )
    }
}

#[cfg(all(
    feature = "shared-core",
    feature = "corestore",
    not(target_arch = "wasm32")
))]
#[derive(Clone)]
pub(crate) struct GroupUpdateHook(
    Arc<dyn Fn(crate::replication::events::GroupUpdate) + Send + Sync + 'static>,
);

#[cfg(all(
    feature = "shared-core",
    feature = "corestore",
    not(target_arch = "wasm32")
))]
impl std::fmt::Debug for GroupUpdateHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("GroupUpdateHook").finish_non_exhaustive()
    }
}

#[cfg(all(
    feature = "shared-core",
    feature = "corestore",
    not(target_arch = "wasm32")
))]
impl GroupUpdateHook {
    pub(crate) fn new(
        callback: impl Fn(crate::replication::events::GroupUpdate) + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(callback))
    }

    fn call(&self, update: crate::replication::events::GroupUpdate) {
        (self.0)(update);
    }
}

/// Hypercore is an append-only log structure.
#[derive(Debug)]
pub struct Hypercore {
    key: [u8; 32],
    manifest: Option<Manifest>,
    pub(crate) key_pair: Option<PartialKeypair>,
    verifier: Option<Verifier>,
    writable: bool,
    readonly: bool,
    compat: bool,
    legacy: bool,
    compatibility_profile: CompatibilityProfile,
    encryption: Option<DefaultEncryption>,
    pub(crate) storage: Storage,
    pub(crate) oplog: Oplog,
    pub(crate) tree: MerkleTree,
    pub(crate) block_store: BlockStore,
    pub(crate) bitfield: Bitfield,
    marks: Bitfield,
    marking: bool,
    repair_mode: bool,
    // Hypercore 11 conflict freeze is process-local. hypercore-storage 3.2.1
    // has no persisted auth field for it, so reopening intentionally clears it.
    frozen: bool,
    closed: bool,
    active: bool,
    weak: bool,
    wait: bool,
    timeout_ms: u64,
    group: Option<[u8; 32]>,
    #[cfg(all(
        feature = "shared-core",
        feature = "corestore",
        not(target_arch = "wasm32")
    ))]
    group_update_hook: Option<GroupUpdateHook>,
    global_cache: Option<GlobalCache>,
    #[cfg(feature = "shared-core")]
    ongc: Option<crate::replication::SessionGcHook>,
    #[cfg(feature = "shared-core")]
    replicator_options: crate::replication::ReplicatorOptions,
    #[cfg(feature = "shared-core")]
    small_wants: Option<bool>,
    skip_flush_count: u8, // autoFlush in Javascript
    header: Header,
    #[cfg(feature = "replication")]
    events: crate::replication::events::Events,
    #[cfg(feature = "shared-core")]
    snapshot_reorg_limits: StdMutex<Vec<Weak<AtomicU64>>>,
}

#[cfg(feature = "replication")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConflictCheck {
    /// The conflict proof or local comparison proof was not authentic.
    Invalid,
    /// The authenticated histories do not conflict at the requested prefix.
    NoConflict,
    /// The remote proof is authentic and the local prefix is missing Merkle nodes.
    /// The caller must publish `repairing` before invoking the repair write path.
    RepairNeeded,
    /// Both histories authenticate but have different Merkle roots.
    Conflict,
}

/// Response from append, matches that of the Javascript result
#[derive(Debug, PartialEq)]
pub struct AppendOutcome {
    /// Length of the hypercore after append
    pub length: u64,
    /// Byte length of the hypercore after append
    pub byte_length: u64,
}

/// Per-store byte usage returned by storage-aware info queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageUsage {
    /// Bytes used by oplog storage.
    pub oplog: u64,
    /// Bytes used by Merkle-tree storage.
    pub tree: u64,
    /// Bytes used by block storage.
    pub blocks: u64,
    /// Bytes used by availability-bitfield storage.
    pub bitfield: u64,
}

/// Info about the hypercore
#[derive(Debug, PartialEq)]
pub struct Info {
    /// Public Hypercore key.
    pub key: [u8; 32],
    /// Discovery key used for peer lookup.
    pub discovery_key: [u8; 32],
    /// Length of the hypercore
    pub length: u64,
    /// Logical byte length of the hypercore. This can be negative after
    /// enabling encryption over pre-existing short plaintext blocks, matching
    /// Hypercore JS 11.x observable behavior.
    pub byte_length: i64,
    /// Continuous length of entries in the hypercore with data
    /// starting from index 0
    pub contiguous_length: u64,
    /// Fork index. 0 if hypercore not forked.
    pub fork: u64,
    /// Per-block encryption padding in bytes.
    pub padding: u64,
    /// Optional storage byte usage. `info()` leaves this unset, matching
    /// Hypercore JS unless storage accounting is explicitly requested.
    pub storage: Option<StorageUsage>,
}

async fn existing_storage_key(storage: &mut Storage) -> Result<Option<[u8; 32]>, HypercoreError> {
    let instructions = match Oplog::open(&None, &None, &None, false, false, true, None) {
        Ok(Either::Left(instructions)) => instructions,
        Ok(Either::Right(outcome)) => return Ok(Some(outcome.header.key)),
        Err(HypercoreError::EmptyStorage { .. }) => return Ok(None),
        Err(error) => return Err(error),
    };
    let infos = storage.read_infos(&instructions).await?;
    match Oplog::open(&None, &None, &None, false, false, true, Some(&infos)) {
        Ok(Either::Right(outcome)) => Ok(Some(outcome.header.key)),
        Ok(Either::Left(_)) => Err(HypercoreError::InvalidOperation {
            context: "Could not inspect existing oplog".into(),
        }),
        Err(HypercoreError::EmptyStorage { .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

impl Hypercore {
    /// Creates/opens new hypercore using given storage and options
    pub(crate) async fn new(
        mut storage: Storage,
        mut options: HypercoreOptions,
    ) -> Result<Hypercore, HypercoreError> {
        if let Some(preopen) = options.preopen.take() {
            preopen.run().await?;
        }

        if let Some(manifest) = options.manifest.take() {
            let manifest = manifest.normalized_structured();
            manifest.validate()?;
            options.manifest = Some(manifest);
        }
        let provided_key_pair = options.key_pair.take();
        let explicit_compat = options.compat == Some(true);
        let creation_compat = options.compat.unwrap_or(false);
        let creation_key_pair = if options.open {
            None
        } else if provided_key_pair.is_some() {
            provided_key_pair.clone()
        } else if options.key.is_some() {
            None
        } else {
            let signing_key = generate_signing_key();
            Some(PartialKeypair {
                public: signing_key.verifying_key(),
                secret: Some(signing_key),
            })
        };

        // Hypercore JS treats overwrite as creation, not as an alternate way to open an
        // existing core. `createIfMissing: false` therefore rejects overwrite even when
        // storage currently contains a valid core.
        if options.overwrite && options.open {
            return Err(HypercoreError::EmptyStorage {
                store: crate::Store::Oplog,
            });
        }

        let force_overwrite = if options.force {
            if let Some(expected_key) = options.key {
                existing_storage_key(&mut storage)
                    .await?
                    .is_some_and(|stored_key| stored_key != expected_key)
            } else {
                false
            }
        } else {
            false
        };
        if force_overwrite && options.open {
            return Err(HypercoreError::EmptyStorage {
                store: crate::Store::Oplog,
            });
        }
        if options.overwrite || force_overwrite {
            storage.reset_for_overwrite().await?;
        }

        // Public Hypercore defaults to manifest-keyed identity. The JS wrapper passes
        // `compat: opts.compat === true` into Core, so legacy signer-key identity is opt-in.
        let mut oplog_open_outcome = match Oplog::open(
            &options.key,
            &creation_key_pair,
            &options.manifest,
            creation_compat,
            explicit_compat,
            options.open,
            None,
        )? {
            Either::Right(value) => value,
            Either::Left(instructions) => {
                let infos = storage.read_infos(&instructions).await?;
                match Oplog::open(
                    &options.key,
                    &creation_key_pair,
                    &options.manifest,
                    creation_compat,
                    explicit_compat,
                    options.open,
                    Some(&infos),
                )? {
                    Either::Right(value) => value,
                    Either::Left(_) => {
                        return Err(HypercoreError::InvalidOperation {
                            context: "Could not open oplog".to_string(),
                        });
                    }
                }
            }
        };
        storage
            .flush_infos(&oplog_open_outcome.infos_to_flush)
            .await?;

        if let Some(expected_key) = options.key
            && expected_key != oplog_open_outcome.header.key
        {
            return Err(HypercoreError::InvalidChecksum {
                context: "Stored Hypercore key does not match requested key".into(),
            });
        }
        let mut persist_option_manifest = false;
        if let Some(expected_manifest) = options.manifest.as_ref() {
            if options.key.is_none()
                && crate::crypto::manifest_hash(expected_manifest)? != oplog_open_outcome.header.key
            {
                return Err(HypercoreError::InvalidChecksum {
                    context: "Manifest does not hash to stored Hypercore key".into(),
                });
            }
            if oplog_open_outcome.header.manifest.is_none() {
                oplog_open_outcome.header.manifest = Some(expected_manifest.clone());
                persist_option_manifest = true;
            }
        }

        let compat = oplog_open_outcome
            .header
            .manifest
            .as_ref()
            .map_or(creation_compat, |manifest| {
                manifest.is_compat(&oplog_open_outcome.header.key)
            });
        let verifier_manifest = oplog_open_outcome.header.manifest.clone().or_else(|| {
            compat.then(|| crate::crypto::default_signer_manifest(oplog_open_outcome.header.key))
        });
        let verifier = verifier_manifest
            .map(|manifest| {
                Verifier::new(
                    manifest,
                    oplog_open_outcome.header.key,
                    compat,
                    options.legacy,
                )
            })
            .transpose()?;

        // Open/create tree
        let mut tree = match MerkleTree::open(
            &oplog_open_outcome.header.tree,
            None,
            #[cfg(feature = "cache")]
            &options.node_cache_options,
        )? {
            Either::Right(value) => value,
            Either::Left(instructions) => {
                let infos = storage.read_infos(&instructions).await?;
                match MerkleTree::open(
                    &oplog_open_outcome.header.tree,
                    Some(&infos),
                    #[cfg(feature = "cache")]
                    &options.node_cache_options,
                )? {
                    Either::Right(value) => value,
                    Either::Left(_) => {
                        return Err(HypercoreError::InvalidOperation {
                            context: "Could not open tree".to_string(),
                        });
                    }
                }
            }
        };

        // Create block store instance
        let block_store = BlockStore::default();

        // Open bitfield
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        let corestore_bitfield_provider = storage.corestore_bitfield_page_provider(false);
        #[cfg(not(all(feature = "corestore", not(target_arch = "wasm32"))))]
        let corestore_bitfield_provider = None;
        let mut bitfield = if let Some(provider) = corestore_bitfield_provider {
            Bitfield::with_provider(crate::Store::Bitfield, provider)
        } else {
            match Bitfield::open(None)? {
                Either::Right(value) => value,
                Either::Left(instruction) => {
                    let info = storage.read_info(instruction).await?;
                    match Bitfield::open(Some(info))? {
                        Either::Right(value) => value,
                        Either::Left(instruction) => {
                            let info = storage.read_info(instruction).await?;
                            match Bitfield::open(Some(info))? {
                                Either::Right(value) => value,
                                Either::Left(_) => {
                                    return Err(HypercoreError::InvalidOperation {
                                        context: "Could not open bitfield".to_string(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        };

        // Hypercore JS sizes the in-memory availability segments from the authenticated
        // tree length even when the backing bitfield contains no downloaded pages.
        bitfield.ensure_length(tree.length);

        // Open persisted mark-and-sweep pages. Marks are deliberately separate from block
        // availability so GC never perturbs replication state while it is tracing live blocks.
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        let corestore_mark_provider = storage.corestore_bitfield_page_provider(true);
        #[cfg(not(all(feature = "corestore", not(target_arch = "wasm32"))))]
        let corestore_mark_provider = None;
        let marks = if let Some(provider) = corestore_mark_provider {
            Bitfield::with_provider(crate::Store::Mark, provider)
        } else {
            match Bitfield::open_for(crate::Store::Mark, None)? {
                Either::Right(value) => value,
                Either::Left(instruction) => {
                    let info = storage.read_info(instruction).await?;
                    match Bitfield::open_for(crate::Store::Mark, Some(info))? {
                        Either::Right(value) => value,
                        Either::Left(instruction) => {
                            let info = storage.read_info(instruction).await?;
                            match Bitfield::open_for(crate::Store::Mark, Some(info))? {
                                Either::Right(value) => value,
                                Either::Left(_) => {
                                    return Err(HypercoreError::InvalidOperation {
                                        context: "Could not open mark bitfield".into(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        };

        // Process entries stored only to the oplog and not yet flushed into bitfield or tree
        if let Some(entries) = oplog_open_outcome.entries {
            for entry in entries.iter() {
                if let Some(user_data) = &entry.user_data {
                    oplog_open_outcome
                        .header
                        .set_user_data(user_data.key.clone(), Some(user_data.value.clone()));
                }
                for node in &entry.tree_nodes {
                    tree.add_node(node.clone());
                }

                if let Some(bitfield_update) = &entry.bitfield {
                    bitfield.update(bitfield_update)?;
                    update_contiguous_length(
                        &mut oplog_open_outcome.header,
                        &bitfield,
                        bitfield_update,
                    )?;
                }
                if let Some(tree_upgrade) = &entry.tree_upgrade {
                    let mut truncate_infos = Vec::new();
                    let mut changeset = loop {
                        let infos =
                            (!truncate_infos.is_empty()).then_some(truncate_infos.as_slice());
                        match tree.truncate(tree_upgrade.length, tree_upgrade.fork, infos)? {
                            Either::Right(value) => break value,
                            Either::Left(instructions) => {
                                truncate_infos
                                    .extend(storage.read_infos_to_vec(&instructions).await?);
                            }
                        }
                    };
                    changeset.ancestors = tree_upgrade.ancestors;
                    if tree_upgrade.signature.is_empty() {
                        // Hypercore JS permits locally persisted unsigned heads through the
                        // advanced `writable: true` append path (and zero/same-fork truncation).
                        // Storage replay must preserve that state instead of manufacturing auth.
                        changeset.hash = Some(changeset.hash());
                        changeset.signature = None;
                    } else {
                        let verifier =
                            verifier
                                .as_ref()
                                .ok_or_else(|| {
                                    HypercoreError::InvalidSignature {
                                context:
                                    "Cannot verify stored tree upgrade before a manifest is known"
                                        .into(),
                            }
                                })?;
                        changeset.verify_and_set_signature(&tree_upgrade.signature, verifier)?;
                    }

                    // Update the header with this changeset to make in-memory value match that
                    // of the stored value.
                    oplog_open_outcome.oplog.update_header_with_changeset(
                        &changeset,
                        None,
                        &mut oplog_open_outcome.header,
                    )?;

                    // Hypercore 11 keeps active reorg tracking in Replicator. Legacy oplog
                    // reorg hints are migration input only and are not replayed into live state.

                    // Commit changeset to in-memory tree
                    tree.commit(changeset)?;
                }
            }
        }

        // Legacy Hypercore storage did not always persist an accurate contiguous-length hint.
        // Hypercore JS migration derives it from the actual availability bitfield, so repair the
        // hint after oplog replay as well. This also makes crash recovery robust to stale hints.
        let repaired_contiguous_hint =
            repair_contiguous_length(&mut oplog_open_outcome.header, &bitfield, tree.length)?;

        if persist_option_manifest || repaired_contiguous_hint {
            // Hypercore JS persists auth supplied while opening an existing manifestless core.
            // Materialize replayed traces first because rotating the oplog header clears them.
            // Do the same when repairing legacy hints so the corrected header is durable.
            let infos = bitfield.flush();
            storage.flush_infos(&infos).await?;
            let infos = tree.flush()?;
            storage.flush_infos(&infos).await?;
            let infos = oplog_open_outcome
                .oplog
                .flush(&oplog_open_outcome.header, false)?;
            storage.flush_infos(&infos).await?;
        }

        let stored_group = storage.read_group().await?;
        let group = match (stored_group, options.group) {
            (Some(stored), Some(requested)) if stored != requested => {
                return Err(HypercoreError::InvalidOperation {
                    context: format!(
                        "Core is already registered to group: {}",
                        stored
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect::<String>()
                    ),
                });
            }
            (Some(stored), _) => Some(stored),
            (None, Some(requested)) => {
                storage.write_group(requested).await?;
                Some(requested)
            }
            (None, None) => None,
        };

        let repair_mode = oplog_open_outcome.header.tree.length > 0 && tree.roots.is_empty();
        let initial_user_data = std::mem::take(&mut options.user_data);
        let oplog = oplog_open_outcome.oplog;
        let header = oplog_open_outcome.header;
        let key = header.key;
        let manifest = header.manifest.clone();
        let key_pair = provided_key_pair.or_else(|| header.key_pair.clone());
        let readonly = !options.writable;
        let writable = !readonly
            && key_pair
                .as_ref()
                .and_then(|key_pair| key_pair.secret.as_ref())
                .is_some();

        let mut core = Hypercore {
            key,
            manifest,
            key_pair,
            group,
            #[cfg(all(
                feature = "shared-core",
                feature = "corestore",
                not(target_arch = "wasm32")
            ))]
            group_update_hook: None,
            global_cache: options.global_cache.take(),
            #[cfg(feature = "shared-core")]
            ongc: options.ongc.take(),
            verifier,
            writable,
            readonly,
            compat,
            legacy: options.legacy,
            compatibility_profile: options.compatibility_profile,
            encryption: options.encryption_key.map(|encryption_key| {
                DefaultEncryption::new_with_profile(
                    encryption_key,
                    &key,
                    options.encryption_is_block_key,
                    compat,
                    options.compatibility_profile,
                )
            }),
            storage,
            oplog,
            tree,
            block_store,
            bitfield,
            marks,
            marking: false,
            repair_mode,
            frozen: false,
            closed: false,
            active: options.active.unwrap_or(!options.weak),
            weak: options.weak,
            wait: options.wait,
            timeout_ms: options.timeout_ms,
            #[cfg(feature = "shared-core")]
            small_wants: options.small_wants,
            #[cfg(feature = "shared-core")]
            replicator_options: crate::replication::ReplicatorOptions {
                min_inflight: options.min_inflight,
                max_inflight: options.max_inflight,
                eager_upgrade: options.eager_upgrade,
                allow_fork: options.allow_fork,
                allow_push: options.allow_push,
                push_only: options.push_only,
                always_latest_block: options.always_latest_block,
                not_downloading_linger_ms: options.not_downloading_linger_ms,
            },
            header,
            skip_flush_count: 0,
            #[cfg(feature = "replication")]
            events: crate::replication::events::Events::new(),
            #[cfg(feature = "shared-core")]
            snapshot_reorg_limits: StdMutex::new(Vec::new()),
        };
        for (key, value) in initial_user_data {
            core.set_user_data(key, Some(value)).await?;
        }
        Ok(core)
    }

    #[cfg(all(
        feature = "shared-core",
        feature = "corestore",
        not(target_arch = "wasm32")
    ))]
    pub(crate) fn set_group_update_hook(&mut self, hook: Option<GroupUpdateHook>) {
        self.group_update_hook = hook;
    }

    #[cfg(feature = "shared-core")]
    pub(crate) fn register_snapshot_reorg_limit(&self, limit: &Arc<AtomicU64>) {
        self.snapshot_reorg_limits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Arc::downgrade(limit));
    }

    #[cfg(feature = "shared-core")]
    fn lower_snapshot_reorg_limits(&self, length: u64) {
        let mut limits = self
            .snapshot_reorg_limits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        limits.retain(|limit| {
            let Some(limit) = limit.upgrade() else {
                return false;
            };
            limit.fetch_min(length, Ordering::AcqRel);
            true
        });
    }

    #[cfg(feature = "shared-core")]
    pub(crate) fn take_ongc(&mut self) -> Option<crate::replication::SessionGcHook> {
        self.ongc.take()
    }

    /// Return the opaque application cache attached to this Core.
    ///
    /// Hypercore JS exposes `null` after the session/core handle closes.
    pub fn global_cache(&self) -> Option<&GlobalCache> {
        if self.closed {
            None
        } else {
            self.global_cache.as_ref()
        }
    }

    /// Wait until the core is ready.
    ///
    /// `HypercoreBuilder::build` opens eagerly, so readiness is already settled by the
    /// time a `Hypercore` value exists. Match Hypercore JS by keeping `ready()` successful
    /// after close instead of turning readiness into a lifecycle check.
    pub async fn ready(&self) -> Result<(), HypercoreError> {
        Ok(())
    }

    /// Whether this core has been closed.
    pub const fn closed(&self) -> bool {
        self.closed
    }

    /// Whether replication activity is enabled for this core.
    pub const fn active(&self) -> bool {
        self.active
    }

    /// Whether the root Hypercore session is weak.
    ///
    /// Pinned Hypercore accepts `weak` on the root constructor as well as child
    /// sessions. Weak roots do not keep the shared Core alive once wrapped by
    /// [`crate::replication::SharedCore`].
    pub const fn weak(&self) -> bool {
        self.weak
    }

    /// Enable or disable replication activity.
    pub fn set_active(&mut self, active: bool) {
        if !self.closed {
            self.active = active;
        }
    }

    /// Persistent local group key associated with this core.
    pub const fn group(&self) -> Option<[u8; 32]> {
        self.group
    }

    /// Register this core with a group. A core cannot be moved to a different group later.
    pub async fn set_group(&mut self, group: [u8; 32]) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        match self.group {
            Some(current) if current != group => Err(HypercoreError::InvalidOperation {
                context: format!(
                    "Core is already registered to group: {}",
                    current
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>()
                ),
            }),
            Some(_) => Ok(()),
            None => {
                self.storage.write_group(group).await?;
                self.group = Some(group);
                Ok(())
            }
        }
    }

    /// Default missing-data wait policy used by high-level shared sessions.
    pub const fn wait(&self) -> bool {
        self.wait
    }

    /// Set the default missing-data wait policy.
    pub fn set_wait(&mut self, wait: bool) {
        self.wait = wait;
    }

    /// Default request timeout in milliseconds. Zero disables the timeout.
    pub const fn timeout(&self) -> u64 {
        self.timeout_ms
    }

    /// Set the default request timeout in milliseconds. Zero disables the timeout.
    pub fn set_timeout(&mut self, timeout_ms: u64) {
        self.timeout_ms = timeout_ms;
    }

    #[cfg(feature = "shared-core")]
    pub(crate) fn replicator_options(&self) -> crate::replication::ReplicatorOptions {
        self.replicator_options.clone()
    }

    #[cfg(feature = "shared-core")]
    pub(crate) const fn small_wants(&self) -> Option<bool> {
        self.small_wants
    }

    #[cfg(all(
        feature = "shared-core",
        feature = "corestore",
        not(target_arch = "wasm32")
    ))]
    pub(crate) fn corestore_storage_read_only(&self) -> bool {
        self.storage.corestore_read_only()
    }

    #[cfg(all(
        feature = "shared-core",
        not(all(feature = "corestore", not(target_arch = "wasm32")))
    ))]
    pub(crate) const fn corestore_storage_read_only(&self) -> bool {
        false
    }

    /// Flush pending state and close this core. Calling close more than once is harmless.
    pub async fn close(&mut self) -> Result<(), HypercoreError> {
        if self.closed {
            return Ok(());
        }
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        let physically_read_only = self.storage.corestore_read_only();
        #[cfg(not(all(feature = "corestore", not(target_arch = "wasm32"))))]
        let physically_read_only = false;
        if !physically_read_only {
            self.flush().await?;
        }
        self.active = false;
        self.closed = true;
        self.storage.release_disk_handles();
        #[cfg(feature = "shared-core")]
        if let Some(ongc) = self.ongc.take() {
            ongc.call();
        }
        Ok(())
    }

    /// Compact persisted storage without changing authenticated or locally available data.
    pub async fn compact(&mut self) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        self.flush().await?;
        match self.storage.compact().await {
            Ok(()) => Ok(()),
            Err(error) => {
                if self.storage.disk_handles_released() {
                    self.active = false;
                    self.closed = true;
                }
                Err(error)
            }
        }
    }

    /// Remove every persisted byte belonging to this core and close it.
    pub async fn purge(&mut self) -> Result<(), HypercoreError> {
        if !self.closed {
            self.flush().await?;
        }
        self.active = false;
        self.closed = true;
        self.storage.purge().await
    }

    fn ensure_open(&self) -> Result<(), HypercoreError> {
        if self.closed {
            Err(HypercoreError::SessionClosed {
                context: "Hypercore is closed".into(),
            })
        } else {
            Ok(())
        }
    }

    fn child_storage_options(&self, open: bool, writable: bool) -> HypercoreOptions {
        let mut options = HypercoreOptions::new();
        options.key = Some(self.key);
        options.open = open;
        options.writable = writable;
        options.wait = self.wait;
        options.timeout_ms = self.timeout_ms;
        options.active = Some(self.active);
        options.weak = self.weak;
        options.group = self.group;
        #[cfg(feature = "shared-core")]
        {
            options.min_inflight = self.replicator_options.min_inflight;
            options.max_inflight = self.replicator_options.max_inflight;
            options.eager_upgrade = self.replicator_options.eager_upgrade;
            options.allow_fork = self.replicator_options.allow_fork;
            options.small_wants = self.small_wants;
            options.allow_push = self.replicator_options.allow_push;
            options.push_only = self.replicator_options.push_only;
            options.always_latest_block = self.replicator_options.always_latest_block;
            options.not_downloading_linger_ms = self.replicator_options.not_downloading_linger_ms;
        }
        if let Some(encryption) = self.encryption.as_ref() {
            let (key, block) = encryption.configuration();
            options.encryption_key = Some(key);
            options.encryption_is_block_key = block;
        }
        options
    }

    /// Create an isolated read-only snapshot at the current authenticated state.
    ///
    /// The snapshot owns an independent storage image, so later truncation or append on
    /// the source cannot invalidate locally available snapshot blocks.
    pub async fn snapshot(&mut self) -> Result<Self, HypercoreError> {
        self.ensure_open()?;
        self.flush().await?;
        let storage = self.storage.clone_snapshot().await?;
        let options = self.child_storage_options(true, false);
        let mut snapshot = Self::new(storage, options).await?;
        if snapshot
            .key_pair
            .as_ref()
            .and_then(|pair| pair.secret.as_ref())
            .is_some()
        {
            snapshot.make_read_only().await?;
            snapshot.readonly = true;
        }
        Ok(snapshot)
    }

    #[cfg(feature = "shared-core")]
    pub(crate) async fn branch_copy(
        &mut self,
        #[cfg(not(target_arch = "wasm32"))] disk_dir: Option<&std::path::PathBuf>,
        #[cfg(target_arch = "wasm32")] disk_dir: Option<&std::path::PathBuf>,
    ) -> Result<Self, HypercoreError> {
        self.ensure_open()?;
        self.flush().await?;
        #[cfg(not(target_arch = "wasm32"))]
        let storage = match disk_dir {
            Some(dir) => self.storage.clone_disk(dir).await?,
            None => self.storage.clone_memory().await?,
        };
        #[cfg(target_arch = "wasm32")]
        let storage = self.storage.clone_memory().await?;

        let options = self.child_storage_options(true, true);
        Self::new(storage, options).await
    }

    #[cfg(all(
        feature = "shared-core",
        feature = "corestore",
        not(target_arch = "wasm32")
    ))]
    fn dependency_branch_options(&self, open: bool) -> HypercoreOptions {
        let mut options = self.child_storage_options(open, false);
        options.manifest = self.manifest.clone();
        options.compat = Some(self.compat);
        options.legacy = self.legacy;
        // Dependency branches deliberately do not copy the parent's secret key.
        // SharedCore supplies the session-local key pair to append/truncate.
        options
    }

    /// Create a copy-on-write dependency branch without copying block data,
    /// bitfield pages, marks, or historical tree pages.
    ///
    /// HypercoreStorage named/atomic sessions share their parent's data pointer
    /// below a dependency boundary. The seven-file backend cannot share a DB
    /// pointer directly, so retain only the O(log n) authenticated Merkle roots
    /// needed to append from the same head and resolve dependency reads through
    /// `SharedCore`'s live parent overlay.
    #[cfg(feature = "shared-core")]
    pub(crate) async fn dependency_branch_copy(
        &mut self,
        #[cfg(not(target_arch = "wasm32"))] disk_dir: Option<&std::path::PathBuf>,
        #[cfg(target_arch = "wasm32")] disk_dir: Option<&std::path::PathBuf>,
    ) -> Result<Self, HypercoreError> {
        // Preserve the complete historical Merkle namespace so checkouts and
        // rebases can authenticate any dependency boundary. Block availability
        // is then removed, making reads resolve through the live parent while
        // retaining the tree records needed by later local suffix writes.
        let mut branch = self.branch_copy(disk_dir).await?;
        let length = branch.length();
        if length != 0 {
            branch.bitfield.set_range(0, length, false)?;
            branch.header.hints.contiguous_length = 0;
            branch.flush().await?;
        }
        branch.header.key_pair = None;
        branch.key_pair = None;
        branch.writable = false;
        branch.readonly = true;
        Ok(branch)
    }

    /// Create a HypercoreStorage-style atomized view over the same Corestore
    /// core/data pointer. Writes are held in the atom's logical overlay and do
    /// not reach RocksDB until the owning SharedAtom publishes them.
    #[cfg(all(
        feature = "shared-core",
        feature = "corestore",
        not(target_arch = "wasm32")
    ))]
    pub(crate) async fn corestore_atomic_copy(
        &mut self,
        atom: &crate::storage::CorestoreAtom,
    ) -> Result<Self, HypercoreError> {
        self.ensure_open()?;
        self.flush().await?;
        let storage = self.storage.clone_corestore_atom(atom).await?;
        Self::new(storage, self.dependency_branch_options(true)).await
    }

    /// Rebuild the in-memory authenticated/storage indexes from this core's
    /// current storage image without replacing the storage backend itself.
    ///
    /// Shared storage atoms publish exact persisted deltas. Reloading in place
    /// after that publication makes the live `Hypercore` observe the mixed
    /// parent/atom tree state without replaying blocks or creating a full copy.
    #[cfg(all(
        feature = "shared-core",
        feature = "corestore",
        not(target_arch = "wasm32")
    ))]
    pub(crate) fn corestore_staticify_source(
        &self,
    ) -> Result<crate::storage::CorestoreStaticifySource, HypercoreError> {
        self.ensure_open()?;
        self.storage
            .corestore_staticify_source()?
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Staticify requires Corestore-backed source storage".into(),
            })
    }

    #[cfg(all(
        feature = "shared-core",
        feature = "corestore",
        not(target_arch = "wasm32")
    ))]
    pub(crate) fn audit_corestore_data(
        &self,
        options: crate::storage::CorestoreDataAuditOptions,
    ) -> Result<Option<crate::storage::CorestoreDataAuditStats>, HypercoreError> {
        self.ensure_open()?;
        self.storage.audit_corestore_data(options)
    }

    /// Reconcile only live state that a physical Corestore audit can invalidate.
    ///
    /// In particular, do not reopen/rebuild the Merkle tree: destructive audit repair
    /// deliberately leaves authenticated roots while pruning corrupt descendants.
    #[cfg(all(
        feature = "shared-core",
        feature = "corestore",
        not(target_arch = "wasm32")
    ))]
    pub(crate) fn reconcile_corestore_audit_tree_ranges(
        &mut self,
        ranges: &[(u64, u64)],
    ) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        if ranges.is_empty() {
            return Ok(());
        }
        self.storage.reconcile_corestore_audit_tree_ranges(ranges)?;
        self.tree.reconcile_storage_node_ranges(ranges);
        Ok(())
    }

    /// Refresh only the persisted Corestore bitfield after an external audit repair.
    ///
    /// The physical audit bypasses the live provider-backed bitfield. Recreate that
    /// view directly from Corestore, without rematerializing tree metadata or changing
    /// contiguous-length hints that pinned Hypercore audit itself does not update.
    #[cfg(all(
        feature = "shared-core",
        feature = "corestore",
        not(target_arch = "wasm32")
    ))]
    pub(crate) fn reload_corestore_bitfield_after_audit(&mut self) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        let provider = self
            .storage
            .corestore_bitfield_page_provider(false)
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Corestore audit bitfield refresh requires Corestore storage".into(),
            })?;
        let mut bitfield = Bitfield::with_provider(crate::Store::Bitfield, provider);
        bitfield.ensure_length(self.tree.length);
        self.bitfield = bitfield;
        Ok(())
    }

    #[cfg(feature = "shared-core")]
    pub(crate) async fn reload_from_storage(&mut self) -> Result<(), HypercoreError> {
        self.ensure_open()?;

        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        self.storage.reload_corestore_view().await?;

        let key = Some(self.key);
        let mut oplog_open_outcome =
            match Oplog::open(&key, &None, &None, self.compat, self.compat, true, None)? {
                Either::Right(value) => value,
                Either::Left(instructions) => {
                    let infos = self.storage.read_infos(&instructions).await?;
                    match Oplog::open(
                        &key,
                        &None,
                        &None,
                        self.compat,
                        self.compat,
                        true,
                        Some(&infos),
                    )? {
                        Either::Right(value) => value,
                        Either::Left(_) => {
                            return Err(HypercoreError::InvalidOperation {
                                context: "Could not reload oplog".into(),
                            });
                        }
                    }
                }
            };
        // Reload is used after a recoverable shared-storage publication. Keep it
        // read-only so every byte changed by the transaction is represented in
        // the caller's undo log. Oplog housekeeping can be persisted by the next
        // normal flush instead of escaping the transaction boundary here.
        if oplog_open_outcome.header.key != self.key {
            return Err(HypercoreError::InvalidChecksum {
                context: "Reloaded Hypercore key does not match live core".into(),
            });
        }

        let compat = oplog_open_outcome
            .header
            .manifest
            .as_ref()
            .map_or(self.compat, |manifest| manifest.is_compat(&self.key));
        let verifier_manifest = oplog_open_outcome
            .header
            .manifest
            .clone()
            .or_else(|| compat.then(|| crate::crypto::default_signer_manifest(self.key)));
        let verifier = verifier_manifest
            .map(|manifest| Verifier::new(manifest, self.key, compat, self.legacy))
            .transpose()?;

        let mut tree = match MerkleTree::open(
            &oplog_open_outcome.header.tree,
            None,
            #[cfg(feature = "cache")]
            &None,
        )? {
            Either::Right(value) => value,
            Either::Left(instructions) => {
                let infos = self.storage.read_infos(&instructions).await?;
                match MerkleTree::open(
                    &oplog_open_outcome.header.tree,
                    Some(&infos),
                    #[cfg(feature = "cache")]
                    &None,
                )? {
                    Either::Right(value) => value,
                    Either::Left(_) => {
                        return Err(HypercoreError::InvalidOperation {
                            context: "Could not reload tree".into(),
                        });
                    }
                }
            }
        };

        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        let corestore_bitfield_provider = self.storage.corestore_bitfield_page_provider(false);
        #[cfg(not(all(feature = "corestore", not(target_arch = "wasm32"))))]
        let corestore_bitfield_provider = None;
        let mut bitfield = if let Some(provider) = corestore_bitfield_provider {
            Bitfield::with_provider(crate::Store::Bitfield, provider)
        } else {
            match Bitfield::open(None)? {
                Either::Right(value) => value,
                Either::Left(instruction) => {
                    let info = self.storage.read_info(instruction).await?;
                    match Bitfield::open(Some(info))? {
                        Either::Right(value) => value,
                        Either::Left(instruction) => {
                            let info = self.storage.read_info(instruction).await?;
                            match Bitfield::open(Some(info))? {
                                Either::Right(value) => value,
                                Either::Left(_) => {
                                    return Err(HypercoreError::InvalidOperation {
                                        context: "Could not reload bitfield".into(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        };
        bitfield.ensure_length(tree.length);

        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        let corestore_mark_provider = self.storage.corestore_bitfield_page_provider(true);
        #[cfg(not(all(feature = "corestore", not(target_arch = "wasm32"))))]
        let corestore_mark_provider = None;
        let marks = if let Some(provider) = corestore_mark_provider {
            Bitfield::with_provider(crate::Store::Mark, provider)
        } else {
            match Bitfield::open_for(crate::Store::Mark, None)? {
                Either::Right(value) => value,
                Either::Left(instruction) => {
                    let info = self.storage.read_info(instruction).await?;
                    match Bitfield::open_for(crate::Store::Mark, Some(info))? {
                        Either::Right(value) => value,
                        Either::Left(instruction) => {
                            let info = self.storage.read_info(instruction).await?;
                            match Bitfield::open_for(crate::Store::Mark, Some(info))? {
                                Either::Right(value) => value,
                                Either::Left(_) => {
                                    return Err(HypercoreError::InvalidOperation {
                                        context: "Could not reload mark bitfield".into(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        };

        if let Some(entries) = oplog_open_outcome.entries.as_ref() {
            for entry in entries.iter() {
                if let Some(user_data) = &entry.user_data {
                    oplog_open_outcome
                        .header
                        .set_user_data(user_data.key.clone(), Some(user_data.value.clone()));
                }
                for node in &entry.tree_nodes {
                    tree.add_node(node.clone());
                }
                if let Some(bitfield_update) = &entry.bitfield {
                    bitfield.update(bitfield_update)?;
                    update_contiguous_length(
                        &mut oplog_open_outcome.header,
                        &bitfield,
                        bitfield_update,
                    )?;
                }
                if let Some(tree_upgrade) = &entry.tree_upgrade {
                    let mut truncate_infos = Vec::new();
                    let mut changeset = loop {
                        let infos =
                            (!truncate_infos.is_empty()).then_some(truncate_infos.as_slice());
                        match tree.truncate(tree_upgrade.length, tree_upgrade.fork, infos)? {
                            Either::Right(value) => break value,
                            Either::Left(instructions) => {
                                truncate_infos
                                    .extend(self.storage.read_infos_to_vec(&instructions).await?);
                            }
                        }
                    };
                    changeset.ancestors = tree_upgrade.ancestors;
                    changeset.hash = Some(changeset.hash());
                    changeset.signature = (!tree_upgrade.signature.is_empty())
                        .then(|| tree_upgrade.signature.clone());
                    oplog_open_outcome.oplog.update_header_with_changeset(
                        &changeset,
                        None,
                        &mut oplog_open_outcome.header,
                    )?;
                    tree.commit(changeset)?;
                }
            }
        }

        repair_contiguous_length(&mut oplog_open_outcome.header, &bitfield, tree.length)?;
        let group = self.storage.read_group().await?;
        let repair_mode = oplog_open_outcome.header.tree.length > 0 && tree.roots.is_empty();

        self.oplog = oplog_open_outcome.oplog;
        self.header = oplog_open_outcome.header;
        self.manifest = self.header.manifest.clone();
        self.verifier = verifier;
        self.compat = compat;
        self.tree = tree;
        self.bitfield = bitfield;
        self.marks = marks;
        self.block_store = BlockStore::default();
        self.group = group;
        self.repair_mode = repair_mode;
        self.frozen = false;
        self.skip_flush_count = 0;
        if let Some(encryption) = self.encryption.as_mut() {
            encryption.reload(&self.key, compat);
        }
        Ok(())
    }

    #[cfg(feature = "shared-core")]
    pub(crate) fn encryption_configuration(&self) -> Option<([u8; 32], bool)> {
        self.encryption
            .as_ref()
            .map(DefaultEncryption::configuration)
    }

    #[cfg(feature = "shared-core")]
    pub(crate) fn encryption_snapshot(&self) -> Option<DefaultEncryption> {
        self.encryption.clone()
    }

    #[cfg(all(feature = "shared-core", not(target_arch = "wasm32")))]
    pub(crate) fn named_session_dir(&self, name: &str) -> Option<std::path::PathBuf> {
        use sha2::{Digest, Sha256};
        let root = self.storage.disk_dir()?;
        // Filesystems commonly limit one path component to 255 bytes. Hash the
        // arbitrary session name instead of doubling it with hex encoding.
        let digest = Sha256::digest(name.as_bytes());
        let encoded: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        Some(root.join("sessions").join(encoded))
    }

    async fn persist_block_value(
        &mut self,
        _index: u64,
        value: &[u8],
        byte_offset: u64,
    ) -> Result<(), HypercoreError> {
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if self.storage.is_corestore() {
            return self.storage.corestore_stage_block_put(_index, value);
        }
        self.storage
            .flush_info(self.block_store.put(value, byte_offset))
            .await
    }

    async fn persist_block_value_owned(
        &mut self,
        _index: u64,
        value: Vec<u8>,
        byte_offset: u64,
    ) -> Result<(), HypercoreError> {
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if self.storage.is_corestore() {
            return self.storage.corestore_stage_block_put_owned(_index, value);
        }
        self.storage
            .flush_info(self.block_store.put_owned(value, byte_offset))
            .await
    }

    async fn clear_block_values(
        &mut self,
        _start: u64,
        _end: u64,
        byte_offset: u64,
        byte_length: u64,
    ) -> Result<(), HypercoreError> {
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if self.storage.is_corestore() {
            return self
                .storage
                .corestore_stage_block_delete_range(_start, Some(_end));
        }
        if byte_length == 0 {
            return Ok(());
        }
        self.storage
            .flush_info(self.block_store.clear(byte_offset, byte_length))
            .await
    }

    async fn truncate_block_values(
        &mut self,
        _from: u64,
        byte_length: u64,
    ) -> Result<(), HypercoreError> {
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if self.storage.is_corestore() {
            return self.storage.corestore_stage_block_delete_range(_from, None);
        }
        self.storage
            .flush_info(StoreInfo::new_truncate(crate::Store::Data, byte_length))
            .await
    }

    #[cfg(feature = "shared-core")]
    pub(crate) async fn truncate_branch(
        &mut self,
        length: u64,
    ) -> Result<AppendOutcome, HypercoreError> {
        self.truncate_unsigned_branch(length, Some(self.tree.fork))
            .await
    }

    #[cfg(feature = "shared-core")]
    async fn truncate_unsigned_branch(
        &mut self,
        length: u64,
        fork: Option<u64>,
    ) -> Result<AppendOutcome, HypercoreError> {
        self.ensure_open()?;
        let fork = match fork {
            Some(fork) => fork,
            None => self
                .tree
                .fork
                .checked_add(1)
                .ok_or_else(|| HypercoreError::BadArgument {
                    context: "Hypercore fork overflow".into(),
                })?,
        };
        if length > self.tree.length {
            return Err(HypercoreError::InvalidOperation {
                context: format!(
                    "Not a truncation, {length} must be less or equal to {}",
                    self.tree.length
                ),
            });
        }
        if self
            .manifest
            .as_ref()
            .and_then(|manifest| manifest.prologue.as_ref())
            .is_some_and(|p| length < p.length)
        {
            return Err(HypercoreError::InvalidOperation {
                context: "Truncation breaks manifest prologue".into(),
            });
        }
        if length == self.tree.length {
            return Ok(AppendOutcome {
                length: self.tree.length,
                byte_length: self.tree.byte_length,
            });
        }
        let old_length = self.tree.length;
        let mut changeset = self.changeset_at(length, fork).await?;
        changeset.fork = fork;
        changeset.upgraded = true;
        changeset.hash = Some(changeset.hash());
        changeset.signature = None;
        let drop = BitfieldUpdate {
            drop: true,
            start: length,
            length: old_length - length,
        };
        let oplog_checkpoint = self.oplog.clone();
        let outcome =
            self.oplog
                .append_changeset(&changeset, Some(drop.clone()), false, &self.header)?;
        self.persist_oplog_infos(oplog_checkpoint, &outcome.infos_to_flush)
            .await?;
        self.header.tree = outcome.tree;
        self.bitfield.update(&drop)?;
        self.header.hints.contiguous_length = self.header.hints.contiguous_length.min(length);
        self.header.hints.remote_contiguous_length =
            self.header.hints.remote_contiguous_length.min(length);
        let data_byte_length = changeset.byte_length;
        self.tree.commit(changeset)?;
        // The oplog entry above is the durable logical commit. Publish the same tree
        // state in memory before the fallible packed-data cleanup so an I/O error cannot
        // leave the header/bitfield on the new head while `length()` still exposes the old one.
        self.truncate_block_values(length, data_byte_length).await?;
        self.flush_bitfield_and_tree_and_oplog(false).await?;
        Ok(AppendOutcome {
            length: self.tree.length,
            byte_length: self.tree.byte_length,
        })
    }

    /// Extend a detached session tree to `length` using authenticated subtree
    /// roots from an older dependency view without making the corresponding
    /// blocks locally available.
    ///
    /// Hypercore storage atoms can outlive a parent truncation. In that case the
    /// atom keeps the authenticated sizes/hashes for the old dependency suffix,
    /// but reads in that suffix are sparse because the current parent no longer
    /// has the blocks. A packed Rust data store still needs those byte lengths so
    /// later atom appends land at the same offsets as Hypercore JS.
    ///
    /// This only stages the Merkle state in memory. A following append/truncate
    /// operation writes the final authenticated head to the oplog. Callers must
    /// discard the detached core if the later operation fails.
    #[cfg(feature = "shared-core")]
    pub(crate) async fn stage_sparse_dependency_from(
        &mut self,
        source: &mut Hypercore,
        length: u64,
        fork: u64,
    ) -> Result<(), HypercoreError> {
        if length < self.tree.length || length > source.tree.length {
            return Err(HypercoreError::InvalidOperation {
                context: format!(
                    "Cannot stage sparse dependency from length {} to {length} using source length {}",
                    self.tree.length, source.tree.length
                ),
            });
        }
        if length == self.tree.length {
            return Ok(());
        }

        // Cover [current, length) with the largest aligned power-of-two
        // subtrees. This keeps work logarithmic for large missing dependency
        // ranges instead of reading one leaf per unavailable block.
        let mut position = self.tree.length;
        let mut dependency_roots = Vec::new();
        while position < length {
            let remaining = length - position;
            let max_power = 1u64 << (63 - remaining.leading_zeros());
            let alignment = if position == 0 {
                max_power
            } else {
                1u64 << position.trailing_zeros()
            };
            let leaves = max_power.min(alignment);
            let index = position
                .checked_mul(2)
                .and_then(|value| value.checked_add(leaves - 1))
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "Sparse dependency Merkle index overflow".into(),
                })?;
            if index > MAX_TREE_INDEX || index > crate::encoding::JS_MAX_SAFE_UINT {
                return Err(HypercoreError::InvalidOperation {
                    context: "Sparse dependency exceeds Merkle storage address space".into(),
                });
            }
            let node = source.tree_storage_node(index).await?.ok_or_else(|| {
                HypercoreError::InvalidOperation {
                    context: format!(
                        "Missing authenticated dependency Merkle node {index} while rebasing atom"
                    ),
                }
            })?;
            if node.hash.iter().all(|byte| *byte == 0) {
                return Err(HypercoreError::InvalidOperation {
                    context: format!(
                        "Dependency Merkle node {index} was cleared and cannot authenticate an atom rebase"
                    ),
                });
            }
            dependency_roots.push(node);
            position =
                position
                    .checked_add(leaves)
                    .ok_or_else(|| HypercoreError::InvalidOperation {
                        context: "Sparse dependency length overflow".into(),
                    })?;
        }

        let mut changeset = self.tree.changeset();
        for node in dependency_roots {
            let mut iter = flat_tree::Iterator::new(node.index);
            changeset.append_root(node, &mut iter)?;
        }
        changeset.fork = fork;
        changeset.upgraded = true;
        changeset.hash = Some(changeset.hash());
        changeset.signature = None;
        self.tree.commit(changeset)?;
        self.bitfield.ensure_length(length);
        Ok(())
    }

    /// Graft the authenticated suffix `[start, source.length())` from another
    /// detached dependency state onto this core without replaying plaintext
    /// appends.
    ///
    /// Named sessions persist their own sparse suffix but resolve the prefix
    /// below `start` through the current parent. If that parent later rewrites a
    /// dependency block to a different byte length, copying the branch's old
    /// physical Data offsets is wrong. Reconstruct the suffix from Merkle state
    /// and relocate only blocks that are actually available locally. Missing
    /// blocks remain authenticated holes exactly as they do in CoreStorage.
    #[cfg(feature = "shared-core")]
    pub(crate) async fn stage_sparse_suffix_from(
        &mut self,
        source: &mut Hypercore,
        start: u64,
    ) -> Result<(), HypercoreError> {
        if self.tree.length != start {
            return Err(HypercoreError::InvalidOperation {
                context: format!(
                    "Sparse suffix target length {} does not match dependency boundary {start}",
                    self.tree.length
                ),
            });
        }
        if start > source.tree.length {
            return Err(HypercoreError::InvalidOperation {
                context: format!(
                    "Sparse suffix boundary {start} exceeds source length {}",
                    source.tree.length
                ),
            });
        }
        if start == source.tree.length {
            return Ok(());
        }

        let source_base_offset = source.byte_offset(start).await?;
        let target_base_offset = self.tree.byte_length;
        let source_length = source.tree.length;
        let source_fork = source.tree.fork;

        self.stage_sparse_dependency_from(source, source_length, source_fork)
            .await?;

        // Copy only Merkle records wholly contained in the private suffix. A
        // node spanning the dependency boundary contains the old parent's hash
        // and must never overwrite the freshly materialized parent prefix.
        let available = source.bitfield.count(start, source_length)?;
        if available != 0 {
            let first_node =
                start
                    .checked_mul(2)
                    .ok_or_else(|| HypercoreError::InvalidOperation {
                        context: "Sparse suffix Merkle start overflow".into(),
                    })?;
            let end_node =
                source_length
                    .checked_mul(2)
                    .ok_or_else(|| HypercoreError::InvalidOperation {
                        context: "Sparse suffix Merkle end overflow".into(),
                    })?;
            for index in first_node..end_node {
                let left = flat_tree::left_span(index) / 2;
                let right = flat_tree::right_span(index) / 2;
                if left < start || right >= source_length {
                    continue;
                }
                if let Some(node) = source.tree_storage_node(index).await? {
                    self.tree.add_node(node);
                }
            }
        }

        // The Rust backend packs block bytes by logical byte offset. Rebase
        // each locally available suffix block relative to the new parent's byte
        // length; unavailable blocks still contribute their authenticated size
        // through the grafted Merkle tree but consume no local Data bytes.
        let mut next_available = source.bitfield.index_of(true, start)?;
        while let Some(index) = next_available.filter(|index| *index < source_length) {
            let source_offset = source.byte_offset(index).await?;
            let relative = source_offset
                .checked_sub(source_base_offset)
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context:
                        "Sparse suffix source byte offset moved before its dependency boundary"
                            .into(),
                })?;
            let target_offset = target_base_offset.checked_add(relative).ok_or_else(|| {
                HypercoreError::InvalidOperation {
                    context: "Sparse suffix target byte offset overflow".into(),
                }
            })?;
            let block = source.get_raw_local(index).await?.ok_or_else(|| {
                HypercoreError::CorruptStorage {
                    store: crate::Store::Data,
                    context: Some(format!(
                        "Bitfield marks named-session block {index} present but Data is missing"
                    )),
                }
            })?;
            self.persist_block_value(index, &block, target_offset)
                .await?;
            self.bitfield.set(index, true)?;
            next_available = match index.checked_add(1) {
                Some(next) => source.bitfield.index_of(true, next)?,
                None => None,
            };
        }

        Ok(())
    }

    /// Stage a dependency checkout in memory without writing an oplog entry or
    /// requiring a signing key. This is used while materializing a storage-atom
    /// view against a parent that advanced after the atom was created. A later
    /// semantic append/truncate writes the final authenticated head.
    #[cfg(feature = "shared-core")]
    pub(crate) async fn stage_dependency_checkout(
        &mut self,
        length: u64,
        fork: u64,
    ) -> Result<(), HypercoreError> {
        if length > self.tree.length {
            return Err(HypercoreError::InvalidOperation {
                context: format!(
                    "Cannot stage dependency checkout {length} beyond current length {}",
                    self.tree.length
                ),
            });
        }
        let old_length = self.tree.length;
        let mut changeset = self.changeset_at(length, fork).await?;
        changeset.fork = fork;
        changeset.upgraded = true;
        changeset.hash = Some(changeset.hash());
        changeset.signature = None;
        self.tree.commit(changeset)?;
        if length < old_length {
            self.bitfield
                .set_range(length, old_length - length, false)?;
        }
        self.header.hints.contiguous_length = self.header.hints.contiguous_length.min(length);
        self.header.hints.remote_contiguous_length =
            self.header.hints.remote_contiguous_length.min(length);
        Ok(())
    }

    /// Persist the Merkle head currently staged in memory without appending a
    /// block or performing another logical truncate.
    ///
    /// Storage atoms keep their last published head as the dependency boundary
    /// for the next epoch. If the parent later advances or reorganizes, an empty
    /// atom flush still has to publish that staged checkout. A normal `flush()`
    /// only writes dirty tree/bitfield pages and would leave the parent header at
    /// its newer head, so write an explicit tree upgrade here.
    #[cfg(feature = "shared-core")]
    pub(crate) async fn persist_staged_head(
        &mut self,
        key_pair: Option<&PartialKeypair>,
    ) -> Result<(), HypercoreError> {
        let mut changeset = self.tree.changeset();
        changeset.fork = self.tree.fork;
        changeset.upgraded = true;

        if let Some(secret) = key_pair.and_then(|pair| pair.secret.as_ref()) {
            let verifier =
                self.verifier
                    .as_ref()
                    .ok_or_else(|| HypercoreError::InvalidSignature {
                        context:
                            "Cannot sign an atom dependency head before the core manifest is known"
                                .into(),
                    })?;
            changeset.hash_and_sign(verifier, secret)?;
        } else {
            // A storage atom is allowed to publish an unsigned local head. This
            // is important for read-only/keyless storage views: publication is
            // a storage transaction, not a second user-level append requiring a
            // signing key that the atom did not need to retain.
            changeset.hash = Some(changeset.hash());
            changeset.signature = None;
        }

        let oplog_checkpoint = self.oplog.clone();
        let outcome = self
            .oplog
            .append_changeset(&changeset, None, false, &self.header)?;
        self.persist_oplog_infos(oplog_checkpoint, &outcome.infos_to_flush)
            .await?;
        self.header.tree = outcome.tree;
        self.flush_bitfield_and_tree_and_oplog(false).await
    }

    #[cfg(feature = "shared-core")]
    pub(crate) async fn append_session<A: AsRef<[u8]>, B: AsRef<[A]>>(
        &mut self,
        batch: B,
        options: AppendOptions<'_>,
        encryption_fork: Option<u64>,
    ) -> Result<AppendOutcome, HypercoreError> {
        let readonly = self.readonly;
        self.readonly = false;
        let result = self
            .append_batch_with_options_and_encryption_fork(batch, options, encryption_fork)
            .await;
        self.readonly = readonly;
        result
    }

    /// Append blocks that are already application-encoded and encrypted. This is
    /// used by session-local custom encryption providers so the core-wide default
    /// provider is not applied a second time.
    #[cfg(feature = "shared-core")]
    pub(crate) async fn append_session_encoded<A: AsRef<[u8]>, B: AsRef<[A]>>(
        &mut self,
        batch: B,
        options: AppendOptions<'_>,
    ) -> Result<AppendOutcome, HypercoreError> {
        self.ensure_open()?;
        let batch = batch.as_ref();
        if self.repair_mode {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot append while repair mode is on".into(),
            });
        }
        // SharedCore owns session capability checks. Named/atomic dependency
        // branches intentionally keep the underlying Hypercore marked read-only
        // because they do not retain the parent's secret key; the session-local
        // key pair supplied below is what authorizes the mutation.
        let effective_key_pair = options.key_pair.or(self.key_pair.as_ref());
        let matching_key_pair =
            effective_key_pair.is_some_and(|key_pair| key_pair.public.to_bytes() == self.key);
        if options.signature.is_none()
            && !options.writable
            && effective_key_pair
                .and_then(|key_pair| key_pair.secret.as_ref())
                .is_none()
        {
            return Err(HypercoreError::NotWritable);
        }
        for block in batch {
            if block.as_ref().len() > MAX_SUGGESTED_BLOCK_SIZE {
                return Err(HypercoreError::BadArgument {
                    context: format!(
                        "Appended block exceeds the maximum suggested block size ({MAX_SUGGESTED_BLOCK_SIZE} bytes)"
                    ),
                });
            }
        }
        let batch_blocks = u64::try_from(batch.len()).map_err(|_| HypercoreError::BadArgument {
            context: "Append batch length does not fit in u64".into(),
        })?;
        let new_length = self.tree.length.checked_add(batch_blocks).ok_or_else(|| {
            HypercoreError::BadArgument {
                context: "Hypercore length overflow".into(),
            }
        })?;
        if options.max_length.is_some_and(|max| new_length > max) {
            return Ok(AppendOutcome {
                length: self.tree.length,
                byte_length: self.tree.byte_length,
            });
        }
        let _ = self.stage_append_manifest_for_matching_key_pair(matching_key_pair)?;
        if batch.is_empty() {
            self.flush().await?;
            return Ok(AppendOutcome {
                length: self.tree.length,
                byte_length: self.tree.byte_length,
            });
        }
        self.append_encoded_batch(batch, options).await
    }

    /// Stream a named-session suffix into this core while producing only one
    /// authenticated head/oplog update.
    ///
    /// The caller wraps this in a recoverable storage transaction. Data blocks
    /// are copied one at a time, so commit memory is bounded by one block plus
    /// the Merkle changeset instead of a full suffix or a sequence of 128-block
    /// public appends with intermediate signatures.
    #[cfg(feature = "shared-core")]
    pub(crate) async fn commit_named_suffix_from(
        &mut self,
        source: &mut Hypercore,
        start: u64,
        end: u64,
        key_pair: Option<&PartialKeypair>,
        signature: Option<&[u8]>,
    ) -> Result<AppendOutcome, HypercoreError> {
        let readonly = self.readonly;
        self.readonly = false;
        let result = self
            .commit_named_suffix_from_inner(source, start, end, key_pair, signature)
            .await;
        self.readonly = readonly;
        result
    }

    #[cfg(feature = "shared-core")]
    async fn commit_named_suffix_from_inner(
        &mut self,
        source: &mut Hypercore,
        start: u64,
        end: u64,
        key_pair: Option<&PartialKeypair>,
        signature: Option<&[u8]>,
    ) -> Result<AppendOutcome, HypercoreError> {
        self.ensure_open()?;
        if self.repair_mode {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot append while repair mode is on".into(),
            });
        }
        if start != self.tree.length || end < start || end > source.length() {
            return Err(HypercoreError::BadArgument {
                context: format!(
                    "Invalid named commit range {start}..{end} for destination length {} and source length {}",
                    self.tree.length,
                    source.length(),
                ),
            });
        }
        if start == end {
            return Ok(AppendOutcome {
                length: self.tree.length,
                byte_length: self.tree.byte_length,
            });
        }

        let effective_key_pair = key_pair.cloned().or_else(|| self.key_pair.clone());
        if self.verifier.is_none()
            && effective_key_pair
                .as_ref()
                .is_some_and(|pair| pair.public.to_bytes() == self.key)
            && self.stage_manifest(crate::crypto::default_signer_manifest(self.key), true)?
        {
            #[cfg(feature = "replication")]
            let _ = self.events.send(crate::replication::events::DataUpgrade {});
        }

        let verifier = self
            .verifier
            .clone()
            .ok_or_else(|| HypercoreError::InvalidSignature {
                context: "Cannot verify a named-session commit before the core manifest is known"
                    .into(),
            })?;
        let signing_key = if signature.is_none() {
            Some(
                effective_key_pair
                    .as_ref()
                    .and_then(|pair| pair.secret.as_ref())
                    .ok_or(HypercoreError::NotWritable)?,
            )
        } else {
            None
        };

        let encryption_fork = self.header.tree.fork;
        let mut changeset = self.tree.changeset();
        for index in start..end {
            let Some(mut plain) = source.get(index).await? else {
                return Err(HypercoreError::InvalidOperation {
                    context: format!("Named-session commit source is missing block {index}"),
                });
            };
            if plain.len() > MAX_SUGGESTED_BLOCK_SIZE {
                return Err(HypercoreError::BadArgument {
                    context: format!(
                        "Appended block exceeds the maximum suggested block size ({MAX_SUGGESTED_BLOCK_SIZE} bytes)"
                    ),
                });
            }

            let encoded = if let Some(encryption) = self.encryption.as_ref() {
                let plain_len = plain.len();
                let encoded_len = plain_len
                    .checked_add(DefaultEncryption::PADDING)
                    .ok_or_else(|| HypercoreError::BadArgument {
                        context: "Encrypted block length overflow".into(),
                    })?;
                plain.resize(encoded_len, 0);
                plain.copy_within(0..plain_len, DefaultEncryption::PADDING);
                plain[..DefaultEncryption::PADDING].fill(0);
                encryption.encrypt(index, &mut plain, encryption_fork)?;
                plain
            } else {
                plain
            };

            let data_offset = changeset.byte_length;
            changeset.append(&encoded)?;
            self.persist_block_value_owned(index, encoded, data_offset)
                .await?;
        }

        if self
            .manifest
            .as_ref()
            .and_then(|manifest| manifest.prologue.as_ref())
            .is_some_and(|p| changeset.length < p.length)
        {
            return Err(HypercoreError::InvalidOperation {
                context: "Append is not consistent with manifest prologue".into(),
            });
        }
        if let Some(signature) = signature {
            changeset.verify_and_set_signature(signature, &verifier)?;
        } else {
            let signing_key = signing_key.ok_or(HypercoreError::NotWritable)?;
            changeset.hash_and_sign(&verifier, signing_key)?;
        }

        let bitfield_update = BitfieldUpdate {
            drop: false,
            start: changeset.ancestors,
            length: changeset.batch_length,
        };
        let oplog_checkpoint = self.oplog.clone();
        let outcome = self.oplog.append_changeset(
            &changeset,
            Some(bitfield_update.clone()),
            false,
            &self.header,
        )?;
        self.persist_oplog_infos(oplog_checkpoint, &outcome.infos_to_flush)
            .await?;
        self.header.tree = outcome.tree;
        self.bitfield.update(&bitfield_update)?;
        update_contiguous_length(&mut self.header, &self.bitfield, &bitfield_update)?;
        self.tree.commit(changeset)?;
        self.flush_bitfield_and_tree_and_oplog(false).await?;

        #[cfg(feature = "replication")]
        {
            let _ = self.events.send(crate::replication::events::DataUpgrade {});
            let _ = self
                .events
                .send(crate::replication::events::Have::from(&bitfield_update));
            self.emit_group_update();
        }

        Ok(AppendOutcome {
            length: self.tree.length,
            byte_length: self.tree.byte_length,
        })
    }

    #[cfg(feature = "shared-core")]
    pub(crate) async fn persist_staged_session_head(
        &mut self,
        key_pair: Option<&PartialKeypair>,
        signature: Option<&[u8]>,
    ) -> Result<AppendOutcome, HypercoreError> {
        self.ensure_open()?;
        let verifier = self
            .verifier
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidSignature {
                context: "Cannot verify a session commit before the core manifest is known".into(),
            })?;
        let mut changeset = self.tree.changeset();
        changeset.upgraded = true;
        if let Some(signature) = signature {
            changeset.verify_and_set_signature(signature, verifier)?;
        } else {
            let secret = key_pair
                .or(self.key_pair.as_ref())
                .and_then(|pair| pair.secret.as_ref())
                .ok_or(HypercoreError::NotWritable)?;
            changeset.hash_and_sign(verifier, secret)?;
        }
        let oplog_checkpoint = self.oplog.clone();
        let outcome = self
            .oplog
            .append_changeset(&changeset, None, false, &self.header)?;
        self.persist_oplog_infos(oplog_checkpoint, &outcome.infos_to_flush)
            .await?;
        self.header.tree = outcome.tree;
        self.tree.commit(changeset)?;
        self.flush_bitfield_and_tree_and_oplog(false).await?;
        Ok(AppendOutcome {
            length: self.tree.length,
            byte_length: self.tree.byte_length,
        })
    }

    #[cfg(feature = "shared-core")]
    pub(crate) async fn truncate_session(
        &mut self,
        length: u64,
        options: TruncateOptions<'_>,
        unsigned: bool,
    ) -> Result<AppendOutcome, HypercoreError> {
        if unsigned {
            return self.truncate_unsigned_branch(length, options.fork).await;
        }
        let readonly = self.readonly;
        self.readonly = false;
        let result = self.truncate_with_options(length, options).await;
        self.readonly = readonly;
        result
    }

    /// Gets basic info about the Hypercore.
    pub fn info(&self) -> Info {
        Info {
            key: self.key,
            discovery_key: self.discovery_key(),
            length: self.length(),
            byte_length: self.byte_length(),
            contiguous_length: self.contiguous_length(),
            fork: self.fork(),
            padding: self.padding() as u64,
            storage: None,
        }
    }

    /// Get core info including physical disk allocation when the storage backend exposes it.
    pub async fn info_with_storage(&self) -> Info {
        self.info_with_storage_now()
    }

    /// Synchronous storage-info snapshot used while a shared-core lock is held.
    ///
    /// The operation performs no I/O: every backend reports cached allocation
    /// counters, so making callers suspend here only makes otherwise-local
    /// futures non-`Send`.
    pub(crate) fn info_with_storage_now(&self) -> Info {
        let mut info = self.info();
        if self.closed {
            return info;
        }
        if let Some((oplog, tree, blocks, bitfield)) = self.storage.disk_usage() {
            info.storage = Some(StorageUsage {
                oplog,
                tree,
                blocks,
                bitfield,
            });
        }
        info
    }

    /// Appends a data slice to the hypercore.
    #[instrument(err, skip_all, fields(data_len = data.len()))]
    pub async fn append(&mut self, data: &[u8]) -> Result<AppendOutcome, HypercoreError> {
        self.ensure_open()?;
        Box::pin(self.append_batch_with_options(&[data], AppendOptions::default())).await
    }

    /// Appends a given batch of data slices to the hypercore.
    #[instrument(err, skip_all, fields(batch_len = batch.as_ref().len()))]
    pub async fn append_batch<A: AsRef<[u8]>, B: AsRef<[A]>>(
        &mut self,
        batch: B,
    ) -> Result<AppendOutcome, HypercoreError> {
        Box::pin(self.append_batch_with_options(batch, AppendOptions::default())).await
    }

    /// Append blocks with the same signature/key/max-length controls as Hypercore JS.
    #[instrument(err, skip_all, fields(batch_len = batch.as_ref().len()))]
    pub async fn append_batch_with_options<A: AsRef<[u8]>, B: AsRef<[A]>>(
        &mut self,
        batch: B,
        options: AppendOptions<'_>,
    ) -> Result<AppendOutcome, HypercoreError> {
        Box::pin(self.append_batch_with_options_and_encryption_fork(batch, options, None)).await
    }

    async fn append_batch_with_options_and_encryption_fork<A: AsRef<[u8]>, B: AsRef<[A]>>(
        &mut self,
        batch: B,
        options: AppendOptions<'_>,
        encryption_fork: Option<u64>,
    ) -> Result<AppendOutcome, HypercoreError> {
        self.ensure_open()?;
        let batch = batch.as_ref();
        if self.repair_mode {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot append while repair mode is on".into(),
            });
        }
        if self.readonly {
            return Err(HypercoreError::NotWritable);
        }
        let effective_key_pair = options.key_pair.or(self.key_pair.as_ref());
        let matching_key_pair =
            effective_key_pair.is_some_and(|key_pair| key_pair.public.to_bytes() == self.key);
        if options.signature.is_none()
            && !options.writable
            && effective_key_pair
                .and_then(|key_pair| key_pair.secret.as_ref())
                .is_none()
        {
            // Hypercore JS rejects a non-writable default session before encoding
            // values or staging a compat manifest.
            return Err(HypercoreError::NotWritable);
        }
        // Hypercore.append runs binary/value encoding (including the session's
        // current padding) before the suggested-size check. `SessionState.append`
        // applies maxLength after that check and only then stages a compat manifest
        // and invokes the preappend encryption hook.
        let encrypted = self.encryption.is_some();
        let padding = self.padding();
        let mut prepared = if encrypted {
            Some(Vec::with_capacity(batch.len()))
        } else {
            None
        };
        if let Some(prepared) = prepared.as_mut() {
            for source in batch {
                let source = source.as_ref();
                let encoded_len = source.len().checked_add(padding).ok_or_else(|| {
                    HypercoreError::BadArgument {
                        context: "Encoded application block length overflow".into(),
                    }
                })?;
                if encoded_len > MAX_SUGGESTED_BLOCK_SIZE {
                    return Err(HypercoreError::BadArgument {
                        context: format!(
                            "Appended block exceeds the maximum suggested block size ({MAX_SUGGESTED_BLOCK_SIZE} bytes)"
                        ),
                    });
                }
                let mut block = vec![0u8; encoded_len];
                block[padding..].copy_from_slice(source);
                prepared.push(block);
            }
        } else {
            for block in batch {
                if block.as_ref().len() > MAX_SUGGESTED_BLOCK_SIZE {
                    return Err(HypercoreError::BadArgument {
                        context: format!(
                            "Appended block exceeds the maximum suggested block size ({MAX_SUGGESTED_BLOCK_SIZE} bytes)"
                        ),
                    });
                }
            }
        }

        let batch_blocks = u64::try_from(batch.len()).map_err(|_| HypercoreError::BadArgument {
            context: "Append batch length does not fit in u64".into(),
        })?;
        let new_length = self.tree.length.checked_add(batch_blocks).ok_or_else(|| {
            HypercoreError::BadArgument {
                context: "Hypercore length overflow".into(),
            }
        })?;
        if options.max_length.is_some_and(|max| new_length > max) {
            return Ok(AppendOutcome {
                length: self.tree.length,
                byte_length: self.tree.byte_length,
            });
        }

        let _ = self.stage_append_manifest_for_matching_key_pair(matching_key_pair)?;

        if batch.is_empty() {
            self.flush().await?;
            return Ok(AppendOutcome {
                length: self.tree.length,
                byte_length: self.tree.byte_length,
            });
        }

        if let Some(mut prepared) = prepared {
            let start = self.tree.length;
            let fork = encryption_fork.unwrap_or(self.header.tree.fork);
            let encryption =
                self.encryption
                    .as_ref()
                    .ok_or_else(|| HypercoreError::InvalidOperation {
                        context: "Encrypted append lost its encryption provider during preappend"
                            .into(),
                    })?;
            for (offset, block) in prepared.iter_mut().enumerate() {
                encryption.encrypt(start + offset as u64, block, fork)?;
            }
            self.append_encoded_batch(&prepared, options).await
        } else {
            self.append_encoded_batch(batch, options).await
        }
    }

    async fn append_encoded_batch<A: AsRef<[u8]>>(
        &mut self,
        batch: &[A],
        options: AppendOptions<'_>,
    ) -> Result<AppendOutcome, HypercoreError> {
        let mut changeset = self.tree.changeset();
        let mut batch_length = 0usize;
        for data in batch {
            batch_length = batch_length
                .checked_add(changeset.append(data.as_ref())?)
                .ok_or_else(|| HypercoreError::BadArgument {
                    context: "Append byte length overflow".into(),
                })?;
        }
        if self
            .manifest
            .as_ref()
            .and_then(|manifest| manifest.prologue.as_ref())
            .is_some_and(|p| changeset.length < p.length)
        {
            return Err(HypercoreError::InvalidOperation {
                context: "Append is not consistent with manifest prologue".into(),
            });
        }

        if let Some(signature) = options.signature {
            let verifier =
                self.verifier
                    .as_ref()
                    .ok_or_else(|| HypercoreError::InvalidSignature {
                        context:
                            "Cannot verify an append signature before the core manifest is known"
                                .into(),
                    })?;
            changeset.verify_and_set_signature(signature, verifier)?;
        } else if let Some(key_pair) = options.key_pair.or(self.key_pair.as_ref()) {
            let secret = key_pair.secret.as_ref().ok_or_else(|| {
                if options.writable {
                    HypercoreError::BadArgument {
                        context: "No signing secret was passed".into(),
                    }
                } else {
                    HypercoreError::NotWritable
                }
            })?;
            let verifier =
                self.verifier
                    .as_ref()
                    .ok_or_else(|| HypercoreError::InvalidSignature {
                        context: "Cannot sign an append before the core manifest is known".into(),
                    })?;
            changeset.hash_and_sign(verifier, secret)?;
        } else if options.writable {
            changeset.hash = Some(changeset.hash());
            changeset.signature = None;
        } else {
            return Err(HypercoreError::NotWritable);
        }

        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if self.storage.is_corestore() {
            let start = self.tree.length;
            for (offset, data) in batch.iter().enumerate() {
                let offset = u64::try_from(offset).map_err(|_| HypercoreError::BadArgument {
                    context: "Hypercore block index overflow".into(),
                })?;
                let index =
                    start
                        .checked_add(offset)
                        .ok_or_else(|| HypercoreError::BadArgument {
                            context: "Hypercore block index overflow".into(),
                        })?;
                self.storage
                    .corestore_stage_block_put(index, data.as_ref())?;
            }
        } else {
            let info = self
                .block_store
                .append_batch(batch, batch_length, self.tree.byte_length);
            self.storage.flush_info(info).await?;
        }

        #[cfg(not(all(feature = "corestore", not(target_arch = "wasm32"))))]
        {
            let info = self
                .block_store
                .append_batch(batch, batch_length, self.tree.byte_length);
            self.storage.flush_info(info).await?;
        }

        let bitfield_update = BitfieldUpdate {
            drop: false,
            start: changeset.ancestors,
            length: changeset.batch_length,
        };
        let oplog_checkpoint = self.oplog.clone();
        let outcome = self.oplog.append_changeset(
            &changeset,
            Some(bitfield_update.clone()),
            false,
            &self.header,
        )?;
        self.persist_oplog_infos(oplog_checkpoint, &outcome.infos_to_flush)
            .await?;
        self.header.tree = outcome.tree;
        self.bitfield.update(&bitfield_update)?;
        update_contiguous_length(&mut self.header, &self.bitfield, &bitfield_update)?;
        self.tree.commit(changeset)?;

        if self.should_flush_bitfield_and_tree_and_oplog() {
            self.flush_bitfield_and_tree_and_oplog(false).await?;
        }

        #[cfg(feature = "replication")]
        {
            use tracing::trace;
            trace!(bitfield_update = ?bitfield_update, "Hypercore.append_batch emit DataUpgrade & Have");
            let _ = self.events.send(crate::replication::events::DataUpgrade {});
            let _ = self
                .events
                .send(crate::replication::events::Have::from(&bitfield_update));
            self.emit_group_update();
        }

        Ok(AppendOutcome {
            length: self.tree.length,
            byte_length: self.tree.byte_length,
        })
    }

    #[cfg(feature = "replication")]
    /// Subscribe to core events relevant to replication
    pub fn event_subscribe(&self) -> crate::replication::events::EventReceiver {
        self.events.subscribe()
    }

    #[cfg(feature = "replication")]
    fn emit_group_update(&self) {
        if let Some(group) = self.group {
            let update = crate::replication::events::GroupUpdate {
                group,
                head: crate::replication::events::GroupHead {
                    key: self.key,
                    length: self.tree.length,
                    fork: self.tree.fork,
                },
            };
            let _ = self.events.send(update.clone());
            #[cfg(all(
                feature = "shared-core",
                feature = "corestore",
                not(target_arch = "wasm32")
            ))]
            if let Some(hook) = &self.group_update_hook {
                hook.call(update);
            }
        }
    }

    /// Check if core has the block at the given `index` locally.
    #[instrument(ret, skip(self))]
    pub fn has(&self, index: u64) -> bool {
        self.bitfield.get(index).unwrap_or(false)
    }

    pub(crate) fn has_checked(&self, index: u64) -> Result<bool, HypercoreError> {
        self.bitfield.get(index)
    }

    /// Check whether every block in `[start, end)` is locally available.
    #[instrument(ret, skip(self))]
    pub fn has_range(&self, start: u64, end: u64) -> Result<bool, HypercoreError> {
        if end <= start {
            return Ok(true);
        }
        self.bitfield.has_range(start, end)
    }

    /// First locally available block at or after `start`. Used by the replication
    /// scheduler to answer large wants without scanning absent blocks one by one.
    #[cfg(feature = "replication")]
    pub(crate) fn next_available(&self, start: u64) -> Result<Option<u64>, HypercoreError> {
        self.bitfield.index_of(true, start)
    }

    /// First locally missing block at or after `start`. Range replication uses
    /// this to expand a logical download without allocating one request object
    /// per block in the requested span.
    #[cfg(feature = "replication")]
    pub(crate) fn next_missing(&self, start: u64) -> Result<Option<u64>, HypercoreError> {
        self.bitfield.index_of(false, start)
    }

    /// Last locally missing block at or before `end`. Range replication uses
    /// this to mirror Hypercore JS `clampRange()` without scanning every block.
    #[cfg(feature = "replication")]
    pub(crate) fn previous_missing(&self, end: u64) -> Result<Option<u64>, HypercoreError> {
        self.bitfield.last_index_of(false, end)
    }

    /// Encode local availability exactly like `Bitfield.want()` in Hypercore JS.
    /// Starts are 32-bit aligned and responses are split at 2,097,152-bit
    /// segment boundaries.
    #[cfg(feature = "replication")]
    pub(crate) fn availability_bitfields(
        &self,
        mut start: u64,
        mut length: u64,
    ) -> Result<Vec<crate::messages::WireBitfield>, HypercoreError> {
        const BITS_PER_SEGMENT: u64 = 2_097_152;
        if start & 31 != 0 {
            let d = start & 31;
            start -= d;
            length = length.saturating_add(d);
        }

        let mut out = Vec::new();
        let mut segment_offset = start & (BITS_PER_SEGMENT - 1);
        let mut segment = (start - segment_offset) / BITS_PER_SEGMENT;

        while length > 0 {
            if let Some(allocated_words) = self.bitfield.segment_word_length(segment) {
                let mut end = (segment_offset + length).min(BITS_PER_SEGMENT);
                if end & 31 != 0 {
                    end += 32 - (end & 31);
                }

                let from_word = (segment_offset / 32) as usize;
                let to_word = ((end / 32) as usize).min(allocated_words);
                let first_word = segment * (BITS_PER_SEGMENT / 32) + from_word as u64;
                let mut bitfield = Vec::with_capacity(to_word.saturating_sub(from_word));
                if from_word < allocated_words {
                    for word in 0..(to_word - from_word) {
                        bitfield.push(self.bitfield.word(first_word + word as u64)?);
                    }
                }
                out.push(crate::messages::WireBitfield {
                    start: segment * BITS_PER_SEGMENT + segment_offset,
                    bitfield,
                });
            }

            // JS subtracts a full segment each iteration rather than the
            // consumed tail, which is observable only for unusual unaligned
            // wants and is intentionally mirrored here.
            segment_offset = 0;
            segment += 1;
            length = length.saturating_sub(BITS_PER_SEGMENT);
        }
        Ok(out)
    }

    /// Read and decrypt a value at `index`, if it is locally available.
    #[instrument(err, skip(self))]
    pub async fn get(&mut self, index: u64) -> Result<Option<Vec<u8>>, HypercoreError> {
        self.get_inner(index, true).await
    }

    /// Read and decrypt a block without emitting a best-effort replication request.
    /// SharedCore uses this so it can emit exactly one durable request after releasing
    /// the core mutex and before it starts waiting for replication.
    #[cfg(feature = "shared-core")]
    pub(crate) async fn get_local(
        &mut self,
        index: u64,
    ) -> Result<Option<Vec<u8>>, HypercoreError> {
        self.get_inner(index, false).await
    }

    async fn get_inner(
        &mut self,
        index: u64,
        emit_request: bool,
    ) -> Result<Option<Vec<u8>>, HypercoreError> {
        self.ensure_open()?;
        if index > crate::encoding::JS_MAX_SAFE_UINT {
            return Err(HypercoreError::BadArgument {
                context: format!("Invalid block index {index}"),
            });
        }
        if self.marking {
            let end = index
                .checked_add(1)
                .ok_or_else(|| HypercoreError::BadArgument {
                    context: "Block index is too large to mark".into(),
                })?;
            self.mark_block(index, end).await?;
        }
        let Some(mut block) = self.get_raw_inner(index, emit_request).await? else {
            return Ok(None);
        };
        if let Some(encryption) = self.encryption.as_ref() {
            if block.len() < DefaultEncryption::PADDING {
                // JS's default encryption provider slices away its eight-byte
                // prefix even when a block predates encryption and is shorter
                // than that prefix. The observable logical value is empty.
                block.clear();
                return Ok(Some(block));
            }
            encryption.decrypt(index, &mut block)?;
            let plain_len = block.len() - DefaultEncryption::PADDING;
            block.copy_within(DefaultEncryption::PADDING.., 0);
            block.truncate(plain_len);
        }
        Ok(Some(block))
    }

    /// Read the authenticated raw block representation.
    ///
    /// For encrypted cores this includes Hypercore's 8-byte encrypted padding and encrypted
    /// payload, exactly as stored, hashed, proved and replicated by Hypercore JS.
    #[instrument(err, skip(self))]
    pub async fn get_raw(&mut self, index: u64) -> Result<Option<Vec<u8>>, HypercoreError> {
        self.get_raw_inner(index, true).await
    }

    /// Read the raw local block without emitting a best-effort replication request.
    #[cfg(feature = "shared-core")]
    pub(crate) async fn get_raw_local(
        &mut self,
        index: u64,
    ) -> Result<Option<Vec<u8>>, HypercoreError> {
        self.get_raw_inner(index, false).await
    }

    /// Notify low-level/manual transports that a scheduler-owned block request
    /// became live. The Replicator remains the request authority; this event is
    /// only an observable wake-up/compatibility signal.
    #[cfg(feature = "shared-core")]
    pub(crate) fn emit_get_request(&self, index: u64) {
        self.events.send_on_get(index);
    }

    async fn get_raw_inner(
        &mut self,
        index: u64,
        emit_request: bool,
    ) -> Result<Option<Vec<u8>>, HypercoreError> {
        #[cfg(not(feature = "replication"))]
        let _ = emit_request;
        self.ensure_open()?;
        if index > crate::encoding::JS_MAX_SAFE_UINT {
            return Err(HypercoreError::BadArgument {
                context: format!("Invalid block index {index}"),
            });
        }
        if index >= self.tree.length {
            #[cfg(feature = "replication")]
            if emit_request {
                self.events.send_on_get(index);
            }
            return Ok(None);
        }

        // Hypercore JS always attempts `state.storage.read().getBlock(index)`
        // before consulting the core-wide availability bitfield. This matters
        // for reopened named sessions: their private suffix blocks are keyed
        // in the session data namespace and remain directly readable even
        // though they are not represented in the default core bitfield.
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if self.storage.is_corestore() {
            return self.storage.corestore_get_block(index);
        }
        if !self.bitfield.get(index)? {
            #[cfg(feature = "replication")]
            if emit_request {
                use tracing::trace;
                trace!(index, "Hypercore emit get event");
                self.events.send_on_get(index);
            }
            return Ok(None);
        }

        let byte_range = self.byte_range(index, None).await?;
        // Zero-length blocks are valid Hypercore values. In the packed Rust data
        // store their logical offset can sit beyond the current physical EOF after
        // earlier sparse clears; no storage read is necessary to recover an empty
        // value, and Hypercore JS returns the empty block directly in this state.
        if byte_range.length == 0 {
            return Ok(Some(Vec::new()));
        }
        let data = match self.block_store.read(&byte_range, None)? {
            Either::Right(value) => value,
            Either::Left(instruction) => {
                let info = self.storage.read_info(instruction).await?;
                match self.block_store.read(&byte_range, Some(info))? {
                    Either::Right(value) => value,
                    Either::Left(_) => {
                        return Err(HypercoreError::InvalidOperation {
                            context: "Could not read block storage range".into(),
                        });
                    }
                }
            }
        };
        Ok(Some(data.into_vec()))
    }

    async fn reload_marks_after_failed_write(
        &mut self,
        write_error: HypercoreError,
    ) -> Result<(), HypercoreError> {
        let restored: Result<Bitfield, HypercoreError> = async {
            #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
            if let Some(provider) = self.storage.corestore_bitfield_page_provider(true) {
                return Ok(Bitfield::with_provider(crate::Store::Mark, provider));
            }

            let first = match Bitfield::open_for(crate::Store::Mark, None)? {
                Either::Right(value) => return Ok(value),
                Either::Left(instruction) => self.storage.read_info(instruction).await?,
            };
            match Bitfield::open_for(crate::Store::Mark, Some(first))? {
                Either::Right(value) => Ok(value),
                Either::Left(instruction) => {
                    let second = self.storage.read_info(instruction).await?;
                    match Bitfield::open_for(crate::Store::Mark, Some(second))? {
                        Either::Right(value) => Ok(value),
                        Either::Left(_) => Err(HypercoreError::InvalidOperation {
                            context: "Could not reload mark bitfield after failed write".into(),
                        }),
                    }
                }
            }
        }
        .await;

        match restored {
            Ok(marks) => {
                self.marks = marks;
                Err(write_error)
            }
            Err(reload_error) => Err(HypercoreError::InvalidOperation {
                context: format!(
                    "mark storage write failed ({write_error}) and durable mark reload failed ({reload_error})"
                ),
            }),
        }
    }

    /// Persist mark bits for `[start, end)`. Marks are independent of block availability.
    pub async fn mark_block(&mut self, start: u64, end: u64) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        // Hypercore JS treats an empty or reversed mark range as a no-op.
        if end <= start {
            return Ok(());
        }
        self.marks.set_range(start, end - start, true)?;
        let infos = self.marks.flush();
        if let Err(error) = self.storage.flush_infos(&infos).await {
            return self.reload_marks_after_failed_write(error).await;
        }
        Ok(())
    }

    /// Delete all persisted GC marks.
    pub async fn clear_markings(&mut self) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        let info = self.marks.clear_all();
        if let Err(error) = self.storage.flush_info(info).await {
            return self.reload_marks_after_failed_write(error).await;
        }
        Ok(())
    }

    /// Start a mark-and-sweep pass. Existing marks are discarded first.
    pub async fn start_marking(&mut self) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        if self.marking {
            return Err(HypercoreError::InvalidOperation {
                context: "Hypercore cannot be GC'ed when already in GC mode".into(),
            });
        }
        self.clear_markings().await?;
        self.marking = true;
        Ok(())
    }

    /// Return whether a sweep would need to invoke `clear` for any logical range.
    ///
    /// Hypercore JS builds clear promises from gaps in the mark bitfield before it
    /// awaits them. Shared-session close compatibility uses this to distinguish a
    /// no-op closed sweep from one that would hit `clear()`'s closed-session guard.
    pub(crate) fn sweep_requires_clear(&self) -> Result<bool, HypercoreError> {
        let length = self.tree.length;
        if length == 0 {
            return Ok(false);
        }
        Ok(self.marks.count(0, length)? < length)
    }

    /// Clear every locally stored, unmarked block and finish the mark-and-sweep pass.
    pub async fn sweep(&mut self) -> Result<ClearOutcome, HypercoreError> {
        self.ensure_open()?;
        let mut removed = 0u64;
        let mut prev = self.tree.length;
        while prev > 0 {
            let Some(mark) = self.marks.last_index_of(true, prev - 1)? else {
                removed += self.clear_inner(0, prev).await?;
                break;
            };
            if mark + 1 < prev {
                removed += self.clear_inner(mark + 1, prev).await?;
            }
            prev = mark;
        }
        self.marking = false;
        self.clear_markings().await?;
        Ok(ClearOutcome { blocks: removed })
    }

    /// Clear data for entries between start and end (exclusive) indexes.
    #[instrument(err, skip(self))]
    pub async fn clear(&mut self, start: u64, end: u64) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        self.clear_inner(start, end).await.map(|_| ())
    }

    /// Clear local block data using Hypercore JS's current `{ diff: true }` semantics.
    ///
    /// Hypercore 11.35.4 initializes the returned diff to `{ blocks: 0 }` but does not
    /// update it in `SessionState.clear`, so the observable block count is always zero.
    #[instrument(err, skip(self))]
    pub async fn clear_with_diff(
        &mut self,
        start: u64,
        end: u64,
    ) -> Result<ClearOutcome, HypercoreError> {
        self.clear_inner(start, end).await?;
        Ok(ClearOutcome { blocks: 0 })
    }

    async fn clear_inner(&mut self, start: u64, end: u64) -> Result<u64, HypercoreError> {
        self.ensure_open()?;
        if start >= end || start >= self.tree.length {
            return Ok(0);
        }
        let end = end.min(self.tree.length);
        let blocks = self.bitfield.count(start, end)?;

        // Match SessionState.clear in Hypercore JS: drop tree nodes along the
        // cleared block's proof path while neither side is needed by any locally
        // available block. This matters for sparse semantics and prevents a cleared
        // core from continuing to serve proof nodes that JS would have discarded.
        let mut tree_delete_indices = Vec::new();
        let mut iter = flat_tree::Iterator::new(start * 2);
        while !self
            .tree
            .roots
            .iter()
            .any(|root| root.index == iter.index())
        {
            let a = iter.index();
            let b = iter.sibling();
            iter.parent();

            let s = flat_tree::left_span(b) / 2;
            let e = flat_tree::right_span(b) / 2 + 1;
            let has = !(s <= start && e <= end) && self.bitfield.count(s, e)? != 0;
            if has {
                break;
            }

            tree_delete_indices.push(a);
            tree_delete_indices.push(b);
        }

        // The Rust data store is byte-packed, unlike CoreStorage's index-addressed
        // block store. Resolve byte boundaries while every authenticated size node is
        // still visible; deleting tree nodes first can make surviving packed blocks
        // impossible to locate.
        let clear_start = if start == 0 {
            0
        } else if let Some(index) = self.bitfield.last_index_of(true, start - 1)? {
            index + 1
        } else {
            0
        };
        let clear_end = self
            .bitfield
            .index_of(true, end)?
            .unwrap_or(self.tree.length);
        let clear_byte_range = if clear_start < clear_end {
            let clear_offset = self.byte_offset(clear_start).await?;
            let end_offset = if clear_end == self.tree.length {
                self.tree.byte_length
            } else {
                self.byte_offset(clear_end).await?
            };
            Some((clear_offset, end_offset.saturating_sub(clear_offset)))
        } else {
            None
        };

        // Capture every proof-path node before mutating storage. Cleared nodes remain
        // logically absent, but their lengths are persisted as zero-hash markers so
        // the packed data store can still address surviving blocks after this clear.
        let mut tree_clear_nodes = Vec::with_capacity(tree_delete_indices.len());
        for index in tree_delete_indices {
            let node = self.tree_storage_node(index).await?;
            tree_clear_nodes.push((index, node));
        }

        let oplog_checkpoint = self.oplog.clone();
        let infos_to_flush = self.oplog.clear(start, end)?;
        self.persist_oplog_infos(oplog_checkpoint, &infos_to_flush)
            .await?;
        self.bitfield.set_range(start, end - start, false)?;

        if start < self.header.hints.contiguous_length {
            self.header.hints.contiguous_length = start;
        }

        if let Some((clear_offset, clear_length)) = clear_byte_range {
            self.clear_block_values(start, end, clear_offset, clear_length)
                .await?;
        } else {
            #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
            if self.storage.is_corestore() {
                self.storage
                    .corestore_stage_block_delete_range(start, Some(end))?;
            }
        }

        let tree_deletes = tree_clear_nodes
            .iter()
            .map(|(index, node)| self.tree.clear_node(*index, node.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        self.storage.flush_infos(&tree_deletes).await?;

        if self.should_flush_bitfield_and_tree_and_oplog() {
            self.flush_bitfield_and_tree_and_oplog(false).await?;
        }
        Ok(blocks)
    }

    /// Return this core's z-base-32 Hypercore ID.
    pub fn id(&self) -> String {
        crate::encode_id(&self.key)
    }

    /// Return the 32-byte Hypercore key.
    pub const fn key(&self) -> &[u8; 32] {
        &self.key
    }

    /// Return the discovery key used to find this core without revealing its public key.
    pub fn discovery_key(&self) -> [u8; 32] {
        crate::crypto::discovery_key(&self.key)
    }

    /// Current block length.
    pub const fn length(&self) -> u64 {
        if self.closed { 0 } else { self.tree.length }
    }

    /// Signed length of this state. A normal session signs its committed tree head.
    pub const fn signed_length(&self) -> u64 {
        if self.closed {
            0
        } else {
            self.header.tree.length
        }
    }

    /// Locally contiguous downloaded prefix, clamped to the current tree length.
    pub fn contiguous_length(&self) -> u64 {
        if self.closed {
            0
        } else {
            self.header.hints.contiguous_length.min(self.tree.length)
        }
    }

    /// Highest contiguous remote prefix learned from peers on the current fork,
    /// clamped to this session's current tree length.
    pub fn remote_contiguous_length(&self) -> u64 {
        if self.closed {
            0
        } else {
            self.header
                .hints
                .remote_contiguous_length
                .min(self.tree.length)
        }
    }

    /// Raw Core header hint used by the `remote-contiguous-length` event. Pinned
    /// Hypercore emits the learned remote prefix before the public getter clamps
    /// it to the local SessionState length.
    #[cfg(feature = "shared-core")]
    pub(crate) fn remote_contiguous_hint(&self) -> u64 {
        self.header.hints.remote_contiguous_length
    }

    /// Number of outstanding storage-recovery operations.
    pub const fn recovering(&self) -> u64 {
        if self.closed {
            0
        } else {
            self.header.hints.recovering
        }
    }

    #[cfg(feature = "shared-core")]
    pub(crate) async fn finish_recovery(&mut self) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        if self.header.hints.recovering == 0 {
            return Ok(());
        }
        self.header.hints.recovering = 0;
        self.flush_bitfield_and_tree_and_oplog(false).await
    }

    /// Whether the core opened with an incomplete Merkle root set and is restricted to repair operations.
    pub const fn repair_mode(&self) -> bool {
        self.repair_mode
    }

    #[cfg(test)]
    pub(crate) fn set_repair_mode_for_test(&mut self, repair_mode: bool) {
        self.repair_mode = repair_mode;
    }

    /// Whether an authenticated same-fork conflict froze this in-memory core.
    /// The flag deliberately does not survive reopen, matching Hypercore 11.35.4
    /// behavior (unchanged since 11.35.2) with hypercore-storage 3.2.1.
    #[cfg(feature = "replication")]
    pub(crate) const fn frozen(&self) -> bool {
        self.frozen
    }

    #[cfg(feature = "replication")]
    pub(crate) async fn update_remote_contiguous_length(
        &mut self,
        length: u64,
    ) -> Result<bool, HypercoreError> {
        if length <= self.header.hints.remote_contiguous_length {
            return Ok(false);
        }
        let previous = self.header.hints.remote_contiguous_length;
        self.header.hints.remote_contiguous_length = length;
        if let Err(error) = self.flush_bitfield_and_tree_and_oplog(false).await {
            self.header.hints.remote_contiguous_length = previous;
            return Err(error);
        }
        Ok(true)
    }

    /// Hypercore JS 11.35 currently exposes this as zero.
    pub const fn contiguous_byte_length(&self) -> u64 {
        0
    }

    /// Current logical byte length, excluding per-block encryption padding.
    ///
    /// Hypercore JS computes this as encoded bytes minus one padding prefix per
    /// authenticated block. Enabling encryption after short plaintext blocks
    /// already exist can therefore make the public value negative.
    pub fn byte_length(&self) -> i64 {
        if self.closed {
            return 0;
        }
        let logical = i128::from(self.tree.byte_length)
            - i128::from(self.tree.length) * i128::from(self.padding() as u64);
        i64::try_from(logical).unwrap_or(if logical < 0 { i64::MIN } else { i64::MAX })
    }

    /// Current authenticated/stored byte length, including encryption padding.
    pub const fn encoded_byte_length(&self) -> u64 {
        self.tree.byte_length
    }

    /// Encryption padding per block.
    pub fn padding(&self) -> usize {
        if self.manifest.is_some() && self.encryption.is_some() {
            DefaultEncryption::PADDING
        } else {
            0
        }
    }

    /// Whether this core uses legacy public-key identity semantics.
    pub const fn compat(&self) -> bool {
        self.compat
    }

    #[cfg(feature = "shared-core")]
    pub(crate) const fn compatibility_profile(&self) -> CompatibilityProfile {
        self.compatibility_profile
    }

    /// Current fork.
    pub const fn fork(&self) -> u64 {
        if self.closed { 0 } else { self.tree.fork }
    }

    /// Return the authentication manifest.
    pub fn manifest(&self) -> Option<&Manifest> {
        self.manifest.as_ref()
    }

    /// Return the canonical encoded manifest, matching `getManifest({ raw: true })`.
    pub fn manifest_raw(&self) -> Result<Option<Vec<u8>>, HypercoreError> {
        use compact_encoding::CompactEncoding;
        self.manifest
            .as_ref()
            .map(|manifest| {
                let mut out = vec![0u8; manifest.encoded_size()?];
                let rest = manifest.encode(&mut out)?;
                debug_assert!(rest.is_empty());
                Ok(out)
            })
            .transpose()
    }

    /// Access the local key pair when one is configured.
    pub fn key_pair(&self) -> Option<&PartialKeypair> {
        self.key_pair.as_ref()
    }

    /// Access the key pair persisted on the shared Core header. Session creation
    /// checks this before falling back to the creating session's local override,
    /// matching Hypercore's `_openSession()` ordering.
    #[cfg(feature = "shared-core")]
    pub(crate) fn header_key_pair(&self) -> Option<&PartialKeypair> {
        self.header.key_pair.as_ref()
    }

    /// Replace the session signing key pair. As in Hypercore JS this does not
    /// alter the core identity; the next signed mutation validates the key against
    /// the manifest and fails if it is not a declared signer.
    pub fn set_key_pair(&mut self, key_pair: Option<PartialKeypair>) {
        self.key_pair = key_pair;
    }

    /// Drop only this detached dependency view's signing capability.
    ///
    /// Corestore named sessions share their parent's auth record, so clearing
    /// `header.key_pair` would incorrectly remove the writer secret for the
    /// default session. Keep shared auth intact while making this local branch
    /// state unsigned/read-only; `SharedCore` explicitly authorizes named and
    /// atomic branch mutations through the session facade.
    #[cfg(all(
        feature = "shared-core",
        feature = "corestore",
        not(target_arch = "wasm32")
    ))]
    pub(crate) fn detach_dependency_signing_capability(&mut self) {
        self.key_pair = None;
        self.writable = false;
        self.readonly = true;
    }

    /// Whether this session can sign normal local writes with its current key pair.
    pub const fn writable(&self) -> bool {
        !self.closed && self.writable
    }

    /// Whether mutation was explicitly disabled for this session.
    pub const fn readonly(&self) -> bool {
        self.readonly
    }

    /// Enable Hypercore's built-in block encryption using an application encryption key.
    pub fn set_encryption_key(&mut self, key: [u8; 32]) {
        self.encryption = Some(DefaultEncryption::new_with_profile(
            key,
            &self.key,
            false,
            self.compat,
            self.compatibility_profile,
        ));
    }

    /// Enable Hypercore's built-in block encryption using an already-derived block key.
    pub fn set_block_encryption_key(&mut self, key: [u8; 32]) {
        self.encryption = Some(DefaultEncryption::new_with_profile(
            key,
            &self.key,
            true,
            self.compat,
            self.compatibility_profile,
        ));
    }

    /// Disable block encryption for this session. Stored blocks are not rewritten.
    pub fn clear_encryption(&mut self) {
        self.encryption = None;
    }

    /// Derive the non-compat block encryption key used by current Hypercore JS.
    pub fn block_encryption_key(key: &[u8; 32], encryption_key: &[u8; 32]) -> [u8; 32] {
        DefaultEncryption::block_encryption_key(key, encryption_key)
    }

    /// Decode and install a raw Hypercore manifest.
    pub async fn set_manifest_raw(&mut self, encoded: &[u8]) -> Result<bool, HypercoreError> {
        self.ensure_open()?;
        use compact_encoding::CompactEncoding;
        if self.manifest.is_some() {
            return Ok(false);
        }
        let (manifest, _) = Manifest::decode(encoded)?;
        if crate::crypto::manifest_hash(&manifest)? != self.key {
            return Err(HypercoreError::InvalidChecksum {
                context: "Manifest hash does not match core key".into(),
            });
        }
        self.install_manifest(manifest, false).await
    }

    /// Install and persist an authentication manifest learned out-of-band or from replication.
    ///
    /// The manifest is accepted only when it authenticates this core's already-known key.
    /// Existing, different authentication material is never replaced implicitly.
    pub async fn set_manifest(&mut self, manifest: Manifest) -> Result<bool, HypercoreError> {
        self.ensure_open()?;
        if self.manifest.is_some() {
            return Ok(false);
        }
        let manifest = manifest.normalized_structured();
        manifest.validate()?;
        if crate::crypto::manifest_hash(&manifest)? != self.key {
            return Err(HypercoreError::InvalidChecksum {
                context: "Manifest hash does not match core key".into(),
            });
        }
        self.install_manifest(manifest, false).await
    }

    /// Stage immutable authentication metadata from the shared Core without
    /// persisting this detached SessionState. Named and atomized states have
    /// private tree/data storage, but Hypercore JS keeps authentication on the
    /// single shared Core object.
    #[cfg(feature = "shared-core")]
    pub(crate) fn stage_manifest_from_parent(
        &mut self,
        parent: &Hypercore,
    ) -> Result<bool, HypercoreError> {
        if self.manifest.is_some() {
            return Ok(false);
        }
        let Some(manifest) = parent.manifest.clone() else {
            return Ok(false);
        };
        if self.key != parent.key {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot synchronize a manifest across different Hypercore keys".into(),
            });
        }
        self.stage_manifest(manifest, parent.compat)
    }

    /// Synchronize shared authentication for a detached SessionState without
    /// making that detached state's private header an independent durability
    /// source. Named sessions use this when they merely observe auth learned by
    /// another session; atomic sessions instead retain the original write in
    /// their atom transaction.
    #[cfg(feature = "shared-core")]
    pub(crate) fn stage_manifest_from_parent_volatile(
        &mut self,
        parent: &Hypercore,
    ) -> Result<bool, HypercoreError> {
        if self.manifest.is_some() {
            return Ok(false);
        }
        let Some(manifest) = parent.manifest.clone() else {
            return Ok(false);
        };
        if self.key != parent.key {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot synchronize a manifest across different Hypercore keys".into(),
            });
        }
        self.stage_manifest_inner(manifest, parent.compat, false)
    }

    /// Restore logical shared authentication without making it serializable.
    /// Used after rolling back a failed SharedCore append: Hypercore JS keeps
    /// `Core.header.manifest` live even though the failed write batch did not
    /// make its auth record durable.
    #[cfg(feature = "shared-core")]
    pub(crate) fn stage_manifest_volatile(
        &mut self,
        manifest: Manifest,
        compat: bool,
    ) -> Result<bool, HypercoreError> {
        self.stage_manifest_inner(manifest, compat, false)
    }

    /// Persist only the currently staged authentication/header checkpoint.
    ///
    /// This deliberately preserves unrelated pending oplog entries. It is used
    /// by legacy named-session storage, where the branch lives in separate files
    /// but JS would have written the shared Core auth and branch head in one
    /// HypercoreStorage transaction.
    #[cfg(feature = "shared-core")]
    pub(crate) async fn persist_staged_auth_checkpoint(&mut self) -> Result<(), HypercoreError> {
        let oplog_checkpoint = self.oplog.clone();
        self.storage.begin_transaction()?;
        let result = async {
            self.write_staged_auth_checkpoint().await?;
            self.storage.commit_transaction()?;
            Ok(())
        }
        .await;

        if let Err(error) = result {
            self.oplog = oplog_checkpoint;
            if self.storage.transaction_active()
                && let Err(rollback) = self.storage.rollback_transaction().await
            {
                return Err(HypercoreError::InvalidOperation {
                    context: format!(
                        "Authentication checkpoint failed ({error}) and rollback failed ({rollback})"
                    ),
                });
            }
            return Err(error);
        }
        self.mark_staged_auth_checkpoint_durable();
        Ok(())
    }

    /// Write the logical shared manifest into the current storage transaction
    /// without opening or committing that transaction.
    #[cfg(feature = "shared-core")]
    pub(crate) async fn write_staged_auth_checkpoint(&mut self) -> Result<(), HypercoreError> {
        let mut durable_header = self.header.clone();
        durable_header.manifest = self.manifest.clone();
        let infos = self.oplog.checkpoint_header(&durable_header)?;
        self.storage.flush_infos(&infos).await
    }

    /// Mark the live serializable header as matching a successfully committed
    /// staged-auth checkpoint.
    #[cfg(feature = "shared-core")]
    pub(crate) fn mark_staged_auth_checkpoint_durable(&mut self) {
        self.header.manifest = self.manifest.clone();
    }

    async fn install_manifest(
        &mut self,
        manifest: Manifest,
        compat: bool,
    ) -> Result<bool, HypercoreError> {
        if self.manifest.is_some() {
            return Ok(false);
        }

        let compat_checkpoint = self.compat;
        let encryption_checkpoint = self.encryption.clone();
        let header_manifest_checkpoint = self.header.manifest.clone();
        let manifest_checkpoint = self.manifest.clone();
        let verifier_checkpoint = self.verifier.clone();

        self.stage_manifest(manifest, compat)?;

        // Persist all pending tree/bitfield state before rotating the oplog header; rotating the
        // header truncates oplog entries and must therefore be atomic with their materialization.
        if let Err(error) = self.flush_bitfield_and_tree_and_oplog(false).await {
            self.compat = compat_checkpoint;
            self.encryption = encryption_checkpoint;
            self.header.manifest = header_manifest_checkpoint;
            self.manifest = manifest_checkpoint;
            self.verifier = verifier_checkpoint;
            return Err(error);
        }

        #[cfg(feature = "replication")]
        {
            // A manifest-only response completes the same upgrade request that a
            // tree-head upgrade would complete in Hypercore JS. Wake sessions that
            // are waiting for authentication metadata before a seek/update.
            let _ = self.events.send(crate::replication::events::DataUpgrade {});
        }

        Ok(true)
    }

    fn stage_append_manifest_for_matching_key_pair(
        &mut self,
        matching_key_pair: bool,
    ) -> Result<bool, HypercoreError> {
        self.stage_append_manifest_for_matching_key_pair_inner(matching_key_pair, true)
    }

    /// Stage append authentication only in live Core state.
    ///
    /// HypercoreStorage atoms mutate the shared JS `Core.header.manifest`
    /// immediately, but the corresponding auth write belongs to the atomized
    /// SessionState transaction and must not become durable through an unrelated
    /// default-state flush. Rust's `Header` is both live and serializable state, so
    /// keep the logical manifest/verifier separate until the atom is published.
    #[cfg(feature = "shared-core")]
    pub(crate) fn stage_append_manifest_for_key_pair_volatile(
        &mut self,
        effective_key_pair: Option<&PartialKeypair>,
    ) -> Result<bool, HypercoreError> {
        self.stage_append_manifest_for_key_pair_inner(effective_key_pair, false)
    }

    fn stage_append_manifest_for_key_pair_inner(
        &mut self,
        effective_key_pair: Option<&PartialKeypair>,
        stage_durable_header: bool,
    ) -> Result<bool, HypercoreError> {
        let matching_key_pair =
            effective_key_pair.is_some_and(|key_pair| key_pair.public.to_bytes() == self.key);
        self.stage_append_manifest_for_matching_key_pair_inner(
            matching_key_pair,
            stage_durable_header,
        )
    }

    fn stage_append_manifest_for_matching_key_pair_inner(
        &mut self,
        matching_key_pair: bool,
        stage_durable_header: bool,
    ) -> Result<bool, HypercoreError> {
        let learned = self.verifier.is_none()
            && matching_key_pair
            && self.stage_manifest_inner(
                crate::crypto::default_signer_manifest(self.key),
                true,
                stage_durable_header,
            )?;
        if learned {
            #[cfg(feature = "replication")]
            {
                // Hypercore JS calls replicator.onupgrade() as soon as _setManifest
                // stages authentication metadata in SessionState.append.
                let _ = self.events.send(crate::replication::events::DataUpgrade {});
            }
        }
        Ok(learned)
    }

    fn stage_manifest(&mut self, manifest: Manifest, compat: bool) -> Result<bool, HypercoreError> {
        self.stage_manifest_inner(manifest, compat, true)
    }

    fn stage_manifest_inner(
        &mut self,
        manifest: Manifest,
        compat: bool,
        stage_durable_header: bool,
    ) -> Result<bool, HypercoreError> {
        if self.manifest.is_some() {
            return Ok(false);
        }
        let verifier = Verifier::new(manifest.clone(), self.key, compat, self.legacy)?;
        self.compat = compat;
        if let Some(encryption) = self.encryption.as_mut() {
            encryption.reload(&self.key, compat);
        }
        if stage_durable_header {
            self.header.manifest = Some(manifest.clone());
        }
        self.manifest = Some(manifest);
        self.verifier = Some(verifier);

        Ok(true)
    }

    /// Read local user data associated with this core. User data is not authenticated or replicated.
    ///
    /// Corestore stores these as keyed records, so this returns an owned value
    /// and performs a point read instead of requiring the full user-data
    /// namespace to be materialized when the core opens.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "an async &self future would require Hypercore: Sync; &mut self keeps the future Send"
    )]
    pub async fn get_user_data(&mut self, key: &str) -> Result<Option<Vec<u8>>, HypercoreError> {
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if self.storage.is_corestore() {
            return self.storage.corestore_get_user_data(key);
        }
        Ok(self.header.user_data(key).map(<[u8]>::to_vec))
    }

    #[cfg(feature = "shared-core")]
    pub(crate) async fn clear_user_data_namespace(&mut self) -> Result<(), HypercoreError> {
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if self.storage.is_corestore() {
            return self.storage.corestore_clear_user_data();
        }
        if self.header.user_data.is_empty() {
            return Ok(());
        }
        let previous = std::mem::take(&mut self.header.user_data);
        if let Err(error) = self.flush_bitfield_and_tree_and_oplog(false).await {
            self.header.user_data = previous;
            return Err(error);
        }
        Ok(())
    }

    #[cfg(feature = "shared-core")]
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "an async &self future would require Hypercore: Sync; &mut self keeps the future Send"
    )]
    pub(crate) async fn user_data_entries(
        &mut self,
    ) -> Result<Vec<(String, Vec<u8>)>, HypercoreError> {
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if self.storage.is_corestore() {
            return self.storage.corestore_user_data_entries();
        }
        Ok(self
            .header
            .user_data
            .iter()
            .map(|entry| (entry.key.clone(), entry.value.clone()))
            .collect())
    }

    #[cfg(feature = "shared-core")]
    pub(crate) fn take_header_user_data_entries(
        &mut self,
    ) -> Result<Vec<(String, Vec<u8>)>, HypercoreError> {
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if self.storage.is_corestore() {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot move keyed Corestore user data through the legacy header".into(),
            });
        }
        Ok(self.header.take_user_data_entries())
    }

    #[cfg(feature = "shared-core")]
    pub(crate) fn replace_header_user_data_entries(
        &mut self,
        entries: Vec<(String, Vec<u8>)>,
    ) -> Result<(), HypercoreError> {
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if self.storage.is_corestore() {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot replace keyed Corestore user data through the legacy header"
                    .into(),
            });
        }
        self.header.replace_user_data_entries(entries);
        Ok(())
    }

    /// Rebase core-wide/local metadata in a branch onto its live dependency
    /// without changing the branch's authenticated tree head.
    ///
    /// Legacy RandomAccess parents are borrowed directly. Corestore reconciliation
    /// keeps only key indexes and streams values so a large user-data namespace is
    /// not duplicated merely to publish an atom.
    #[cfg(feature = "shared-core")]
    pub(crate) async fn sync_dependency_metadata_from_parent(
        &mut self,
        parent_core: &Hypercore,
        touched_user_data: &std::collections::HashSet<String>,
        remote_contiguous_length: u64,
        recovering: u64,
    ) -> Result<(), HypercoreError> {
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        let parent_owned_keys = if parent_core.storage.is_corestore() {
            Some(parent_core.storage.corestore_user_data_keys()?)
        } else {
            None
        };

        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        let parent_keys: std::collections::HashSet<&str> =
            if let Some(keys) = parent_owned_keys.as_ref() {
                keys.iter().map(String::as_str).collect()
            } else {
                parent_core
                    .header
                    .user_data
                    .iter()
                    .map(|entry| entry.key.as_str())
                    .collect()
            };

        #[cfg(not(all(feature = "corestore", not(target_arch = "wasm32"))))]
        let parent_keys: std::collections::HashSet<&str> = parent_core
            .header
            .user_data
            .iter()
            .map(|entry| entry.key.as_str())
            .collect();

        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if self.storage.is_corestore() {
            // Keep only key indexes. Values can approach the 64 MiB external-header
            // limit, so stream parent values and point-read touched/current values
            // rather than materializing both namespaces at once.
            let current_keys = self.storage.corestore_user_data_keys()?;
            for key in &current_keys {
                if !touched_user_data.contains(key) && !parent_keys.contains(key.as_str()) {
                    self.storage.corestore_set_user_data(key, None)?;
                }
            }

            if parent_core.storage.is_corestore() {
                parent_core
                    .storage
                    .corestore_for_each_user_data(&mut |key, value| {
                        if touched_user_data.contains(key) {
                            return Ok(());
                        }
                        if self.storage.corestore_get_user_data(key)?.as_deref() != Some(value) {
                            self.storage.corestore_set_user_data(key, Some(value))?;
                        }
                        Ok(())
                    })?;
            } else {
                for entry in &parent_core.header.user_data {
                    if touched_user_data.contains(&entry.key) {
                        continue;
                    }
                    if self.storage.corestore_get_user_data(&entry.key)?.as_deref()
                        != Some(entry.value.as_slice())
                    {
                        self.storage
                            .corestore_set_user_data(&entry.key, Some(&entry.value))?;
                    }
                }
            }

            // An explicit same-value branch write still has ordering semantics.
            // If the parent changed that key after the atom was created, replay
            // the branch's current value/deletion even though the isolated state
            // itself does not need another mutation.
            for key in touched_user_data {
                let branch_value = self.storage.corestore_get_user_data(key)?;
                let differs = if parent_core.storage.is_corestore() {
                    branch_value != parent_core.storage.corestore_get_user_data(key)?
                } else {
                    branch_value.as_deref() != parent_core.header.user_data(key)
                };
                if differs {
                    self.storage
                        .corestore_set_user_data(key, branch_value.as_deref())?;
                }
            }
            let mut changed = false;
            if self.header.hints.remote_contiguous_length != remote_contiguous_length {
                self.header.hints.remote_contiguous_length = remote_contiguous_length;
                changed = true;
            }
            if self.header.hints.recovering != recovering {
                self.header.hints.recovering = recovering;
                changed = true;
            }
            if changed {
                self.flush_bitfield_and_tree_and_oplog(false).await?;
            }
            return Ok(());
        }

        let mut changed = false;
        let stale: Vec<String> = self
            .header
            .user_data
            .iter()
            .filter(|entry| {
                !touched_user_data.contains(&entry.key) && !parent_keys.contains(entry.key.as_str())
            })
            .map(|entry| entry.key.clone())
            .collect();
        for key in stale {
            self.header.set_user_data(key, None);
            changed = true;
        }

        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if parent_core.storage.is_corestore() {
            parent_core
                .storage
                .corestore_for_each_user_data(&mut |key, value| {
                    if touched_user_data.contains(key) {
                        return Ok(());
                    }
                    if self.header.user_data(key) != Some(value) {
                        self.header
                            .set_user_data(key.to_owned(), Some(value.to_vec()));
                        changed = true;
                    }
                    Ok(())
                })?;
        } else {
            for entry in &parent_core.header.user_data {
                if touched_user_data.contains(&entry.key) {
                    continue;
                }
                if self.header.user_data(&entry.key) != Some(entry.value.as_slice()) {
                    self.header
                        .set_user_data(entry.key.clone(), Some(entry.value.clone()));
                    changed = true;
                }
            }
        }

        #[cfg(not(all(feature = "corestore", not(target_arch = "wasm32"))))]
        for entry in &parent_core.header.user_data {
            if touched_user_data.contains(&entry.key) {
                continue;
            }
            if self.header.user_data(&entry.key) != Some(entry.value.as_slice()) {
                self.header
                    .set_user_data(entry.key.clone(), Some(entry.value.clone()));
                changed = true;
            }
        }

        for key in touched_user_data {
            #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
            let differs = if parent_core.storage.is_corestore() {
                let parent_value = parent_core.storage.corestore_get_user_data(key)?;
                self.header.user_data(key) != parent_value.as_deref()
            } else {
                self.header.user_data(key) != parent_core.header.user_data(key)
            };
            #[cfg(not(all(feature = "corestore", not(target_arch = "wasm32"))))]
            let differs = self.header.user_data(key) != parent_core.header.user_data(key);

            if differs {
                // The branch already contains the intended value. Marking the
                // header dirty is enough to journal it and make the explicit
                // write win over a newer parent value.
                changed = true;
            }
        }
        if self.header.hints.remote_contiguous_length != remote_contiguous_length {
            self.header.hints.remote_contiguous_length = remote_contiguous_length;
            changed = true;
        }
        if self.header.hints.recovering != recovering {
            self.header.hints.recovering = recovering;
            changed = true;
        }
        if changed {
            self.flush_bitfield_and_tree_and_oplog(false).await?;
        }
        Ok(())
    }

    /// Set or delete local user data. Passing `None` deletes the key.
    pub async fn set_user_data(
        &mut self,
        key: impl Into<String>,
        value: Option<Vec<u8>>,
    ) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        let key = key.into();
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if self.storage.is_corestore() {
            let existing = self.storage.corestore_get_user_data(&key)?;
            if existing.as_deref() == value.as_deref() {
                return Ok(());
            }
            return self.storage.corestore_set_user_data(&key, value.as_deref());
        }
        let existing = self.header.user_data(&key);
        if existing == value.as_deref() {
            return Ok(());
        }

        let undo = self.header.update_user_data(key, value).ok_or_else(|| {
            HypercoreError::InvalidOperation {
                context: "User-data mutation unexpectedly produced no change".into(),
            }
        })?;
        // User data is local state. Persist it immediately in the rotated header instead of
        // abusing an oplog value as a deletion sentinel (empty buffers are valid values).
        if let Err(error) = self.flush_bitfield_and_tree_and_oplog(false).await {
            self.header.rollback_user_data(undo);
            return Err(error);
        }
        Ok(())
    }

    /// Return the authenticated tree hash at `length`.
    pub async fn tree_hash(&mut self, length: u64) -> Result<[u8; 32], HypercoreError> {
        self.ensure_open()?;
        if length > crate::encoding::JS_MAX_SAFE_UINT {
            return Err(HypercoreError::BadArgument {
                context: format!("Invalid tree length {length}"),
            });
        }
        if length > self.tree.length {
            return Err(HypercoreError::InvalidOperation {
                context: "Expected Merkle roots beyond the current tree length".into(),
            });
        }
        let changeset = self.changeset_at(length, self.tree.fork).await?;
        changeset
            .hash()
            .as_ref()
            .try_into()
            .map_err(|_| HypercoreError::InvalidChecksum {
                context: "Tree hash was not 32 bytes".into(),
            })
    }

    /// Whether every Merkle root needed to prove the prefix at `length` is present locally.
    ///
    /// This is Hypercore JS `MerkleTree.upgradeable(state, length)`: it deliberately
    /// checks root availability only. A sparse core must not advertise `canUpgrade`
    /// merely because its signed head is longer than the peer's.
    #[cfg(feature = "replication")]
    pub(crate) async fn upgradeable(&mut self, length: u64) -> Result<bool, HypercoreError> {
        if length == 0 {
            return Ok(true);
        }
        if length >= self.tree.length {
            return Ok(false);
        }

        let mut roots = Vec::new();
        flat_tree::full_roots(
            length
                .checked_mul(2)
                .ok_or_else(|| HypercoreError::BadArgument {
                    context: "Upgradeable tree length overflow".into(),
                })?,
            &mut roots,
        );
        let instructions = roots
            .into_iter()
            .map(|index| {
                StoreInfoInstruction::new_content_allow_miss(crate::Store::Tree, index * 40, 40)
            })
            .collect::<Vec<_>>();
        let infos = self.storage.read_infos_to_vec(&instructions).await?;
        Ok(infos.iter().all(|info| !info.miss))
    }

    /// Return the exact bytes signed by Hypercore for the tree at `length`/`fork`.
    pub async fn signable(&mut self, length: u64, fork: u64) -> Result<Box<[u8]>, HypercoreError> {
        self.ensure_open()?;
        let hash = self.tree_hash(length).await?;
        crate::crypto::signable_tree(&self.key, &hash, length, fork)
    }

    /// Produce a partial multisignature proof for this core's current tree.
    ///
    /// This is the Rust equivalent of Hypercore JS `multisig.partialSignature`.
    /// `from` is the common signed length and `to` defaults to the current tree
    /// length. When an encoded current multisignature is supplied, its first raw
    /// signer signature is extracted exactly as JS does.
    pub async fn partial_signature(
        &mut self,
        signer: u64,
        from: u64,
        to: Option<u64>,
        signature: Option<&[u8]>,
    ) -> Result<Option<PartialSignature>, HypercoreError> {
        if from > self.tree.length {
            return Ok(None);
        }

        let to = to.unwrap_or(self.tree.length);
        if to > self.tree.length {
            return Err(HypercoreError::InvalidOperation {
                context: "Invalid partial-signature upgrade".into(),
            });
        }

        let signature = signature
            .or(self.tree.signature.as_deref())
            .ok_or_else(|| HypercoreError::InvalidSignature {
                context: "Partial signature requires an authenticated tree signature".into(),
            })?;
        let raw: [u8; 64] = if signature.len() == 64 {
            signature
                .try_into()
                .map_err(|_| HypercoreError::InvalidSignature {
                    context: "Partial signature has an invalid raw length".into(),
                })?
        } else {
            MultiSignature::decode(signature)?
                .proofs
                .first()
                .ok_or_else(|| HypercoreError::InvalidSignature {
                    context: "Encoded multisignature contains no signer proofs".into(),
                })?
                .signature
        };

        let nodes = if to <= from {
            Vec::new()
        } else {
            let proof = self
                .create_proof(
                    None,
                    None,
                    None,
                    Some(RequestUpgrade {
                        start: from,
                        length: to - from,
                    }),
                )
                .await?
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "Could not create partial-signature upgrade proof".into(),
                })?;
            proof
                .upgrade
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "Partial-signature proof did not contain an upgrade".into(),
                })?
                .nodes
        };

        Ok(Some(PartialSignature {
            signer,
            signature: raw,
            patch: to.saturating_sub(from),
            nodes,
        }))
    }

    /// Find the block containing logical byte offset `bytes`, returning `(block_index, block_offset)`.
    /// Encryption padding is excluded, matching Hypercore JS.
    pub async fn seek(&mut self, bytes: u64) -> Result<Option<(u64, u64)>, HypercoreError> {
        self.seek_with_padding(bytes, self.padding() as u64).await
    }

    pub(crate) async fn seek_with_padding(
        &mut self,
        bytes: u64,
        padding: u64,
    ) -> Result<Option<(u64, u64)>, HypercoreError> {
        Ok(self.seek_with_padding_state(bytes, padding).await?.0)
    }

    pub(crate) async fn seek_with_padding_state(
        &mut self,
        bytes: u64,
        padding: u64,
    ) -> Result<(Option<(u64, u64)>, Option<(u64, u64)>), HypercoreError> {
        match self.tree.logical_seek(bytes, padding, None)? {
            Either::Right(LogicalSeekResult::Found(index, offset)) => {
                Ok((Some((index, offset)), None))
            }
            Either::Right(LogicalSeekResult::Pending { start, end }) => {
                if self.closed {
                    Err(HypercoreError::SessionClosed {
                        context: "Hypercore is closed".into(),
                    })
                } else {
                    Ok((None, Some((start, end))))
                }
            }
            Either::Left(mut instructions) => {
                let mut infos = Vec::new();
                loop {
                    infos.extend(self.storage.read_infos_to_vec(&instructions).await?);
                    match self.tree.logical_seek(bytes, padding, Some(&infos))? {
                        Either::Right(LogicalSeekResult::Found(index, offset)) => {
                            return Ok((Some((index, offset)), None));
                        }
                        Either::Right(LogicalSeekResult::Pending { start, end }) => {
                            return if self.closed {
                                Err(HypercoreError::SessionClosed {
                                    context: "Hypercore is closed".into(),
                                })
                            } else {
                                Ok((None, Some((start, end))))
                            };
                        }
                        Either::Left(next) => instructions = next,
                    }
                }
            }
        }
    }

    /// Truncate to `length` and increment the fork, matching Hypercore JS defaults.
    pub async fn truncate(&mut self, length: u64) -> Result<AppendOutcome, HypercoreError> {
        self.ensure_open()?;
        self.truncate_with_options(length, TruncateOptions::default())
            .await
    }

    /// Truncate with explicit fork/signature/key controls.
    pub async fn truncate_with_options(
        &mut self,
        length: u64,
        options: TruncateOptions<'_>,
    ) -> Result<AppendOutcome, HypercoreError> {
        self.ensure_open()?;
        if self.repair_mode {
            return Err(HypercoreError::InvalidOperation {
                context: "Cannot truncate while repair mode is on".into(),
            });
        }
        let fork = match options.fork {
            Some(fork) => fork,
            None => self
                .tree
                .fork
                .checked_add(1)
                .ok_or_else(|| HypercoreError::BadArgument {
                    context: "Hypercore fork overflow".into(),
                })?,
        };
        if self.readonly && (length > 0 || fork != self.tree.fork) {
            return Err(HypercoreError::NotWritable);
        }
        if length > self.tree.length {
            return Err(HypercoreError::InvalidOperation {
                context: format!(
                    "Not a truncation, {length} must be less or equal to {}",
                    self.tree.length
                ),
            });
        }
        if self
            .manifest
            .as_ref()
            .and_then(|manifest| manifest.prologue.as_ref())
            .is_some_and(|p| length < p.length)
        {
            return Err(HypercoreError::InvalidOperation {
                context: "Truncation breaks manifest prologue".into(),
            });
        }

        let old_length = self.tree.length;
        let mut changeset = self.changeset_at(length, fork).await?;
        changeset.fork = fork;
        changeset.upgraded = true;

        if let Some(signature) = options.signature {
            let verifier =
                self.verifier
                    .as_ref()
                    .ok_or_else(|| HypercoreError::InvalidSignature {
                        context:
                            "Cannot verify a truncation signature before the core manifest is known"
                                .into(),
                    })?;
            changeset.verify_and_set_signature(signature, verifier)?;
        } else if length == 0
            && fork == self.tree.fork
            && options
                .key_pair
                .or(self.key_pair.as_ref())
                .and_then(|pair| pair.secret.as_ref())
                .is_none()
        {
            // Hypercore JS permits the one non-writable truncation that cannot create a
            // new authenticated history: truncating to zero without changing the fork.
            // Test this before trying the public-only default key pair: SessionState.truncate
            // only signs when an actual secret key exists.
            changeset.hash = Some(changeset.hash());
            changeset.signature = None;
        } else if let Some(key_pair) = options.key_pair.or(self.key_pair.as_ref()) {
            let secret = key_pair
                .secret
                .as_ref()
                .ok_or(HypercoreError::NotWritable)?;
            let verifier =
                self.verifier
                    .as_ref()
                    .ok_or_else(|| HypercoreError::InvalidSignature {
                        context: "Cannot sign a truncation before the core manifest is known"
                            .into(),
                    })?;
            changeset.hash_and_sign(verifier, secret)?;
        } else {
            return Err(HypercoreError::NotWritable);
        }

        let drop = BitfieldUpdate {
            drop: true,
            start: length,
            length: old_length - length,
        };
        let oplog_checkpoint = self.oplog.clone();
        let outcome =
            self.oplog
                .append_changeset(&changeset, Some(drop.clone()), false, &self.header)?;
        self.persist_oplog_infos(oplog_checkpoint, &outcome.infos_to_flush)
            .await?;
        self.header.tree = outcome.tree;
        self.bitfield.update(&drop)?;
        if length < self.header.hints.contiguous_length {
            self.header.hints.contiguous_length = length;
            self.header.hints.remote_contiguous_length =
                self.header.hints.remote_contiguous_length.min(length);
        }
        let data_byte_length = changeset.byte_length;
        self.tree.commit(changeset)?;
        self.truncate_block_values(length, data_byte_length).await?;
        self.flush_bitfield_and_tree_and_oplog(false).await?;

        #[cfg(feature = "replication")]
        {
            let _ = self.events.send(crate::replication::events::DataUpgrade {});
            self.emit_group_update();
        }

        Ok(AppendOutcome {
            length: self.tree.length,
            byte_length: self.tree.byte_length,
        })
    }

    /// Create a proof for given request.
    #[instrument(err, skip_all)]
    pub async fn create_proof(
        &mut self,
        block: Option<RequestBlock>,
        hash: Option<RequestBlock>,
        seek: Option<RequestSeek>,
        upgrade: Option<RequestUpgrade>,
    ) -> Result<Option<Proof>, HypercoreError> {
        self.create_proof_inner(block, hash, seek, upgrade, false, false)
            .await
    }

    /// Create a proof and optionally attach this core's authentication manifest.
    ///
    /// Hypercore's wire protocol requests manifests independently from block/hash/seek/upgrade
    /// proof material, but transports them in the same data message.
    #[instrument(err, skip_all)]
    pub async fn create_proof_with_manifest(
        &mut self,
        block: Option<RequestBlock>,
        hash: Option<RequestBlock>,
        seek: Option<RequestSeek>,
        upgrade: Option<RequestUpgrade>,
        include_manifest: bool,
    ) -> Result<Option<Proof>, HypercoreError> {
        self.create_proof_inner(block, hash, seek, upgrade, include_manifest, false)
            .await
    }

    /// Replication proof generation differs from the public `proof()` surface in one
    /// important detail: a requested block that is not locally available must result in
    /// NoData rather than a Data message carrying `block.value = null`.
    #[cfg(feature = "replication")]
    pub(crate) async fn create_replication_proof_with_manifest(
        &mut self,
        block: Option<RequestBlock>,
        hash: Option<RequestBlock>,
        seek: Option<RequestSeek>,
        upgrade: Option<RequestUpgrade>,
        include_manifest: bool,
    ) -> Result<Option<Proof>, HypercoreError> {
        self.create_proof_inner(block, hash, seek, upgrade, include_manifest, true)
            .await
    }

    async fn create_proof_inner(
        &mut self,
        block: Option<RequestBlock>,
        hash: Option<RequestBlock>,
        seek: Option<RequestSeek>,
        upgrade: Option<RequestUpgrade>,
        include_manifest: bool,
        require_block_value: bool,
    ) -> Result<Option<Proof>, HypercoreError> {
        self.ensure_open()?;
        let mut upgrade = upgrade;
        if let (Some(prologue), Some(upgrade)) = (
            self.manifest
                .as_ref()
                .and_then(|manifest| manifest.prologue.as_ref()),
            upgrade.as_mut(),
        ) && upgrade.start < prologue.length
        {
            // Hypercore JS expands upgrades that begin inside a manifest prologue
            // to cover the complete authenticated prologue prefix.
            upgrade.start = 0;
            upgrade.length = prologue.length;
        }
        if block.is_none() && hash.is_none() && seek.is_none() && upgrade.is_none() {
            return Ok(Some(Proof {
                fork: self.tree.fork,
                block: None,
                hash: None,
                seek: None,
                upgrade: None,
                manifest: if include_manifest {
                    self.manifest.clone()
                } else {
                    None
                },
            }));
        }

        let valueless_proof = self
            .create_valueless_proof(block, hash, seek, upgrade)
            .await?;
        let value = if let Some(block) = valueless_proof.block.as_ref() {
            let value = self.get_raw(block.index).await?;
            if require_block_value && value.is_none() {
                return Ok(None);
            }
            value
        } else {
            None
        };
        let mut proof = valueless_proof.into_proof(value);
        if include_manifest {
            proof.manifest = self.manifest.clone();
        }
        Ok(Some(proof))
    }

    fn validate_prologue_upgrade(proof: &Proof, verifier: &Verifier) -> Result<(), HypercoreError> {
        let (Some(prologue), Some(upgrade)) = (
            verifier.manifest().prologue.as_ref(),
            proof.upgrade.as_ref(),
        ) else {
            return Ok(());
        };
        if upgrade.start < prologue.length
            && (upgrade.start != 0 || upgrade.length < prologue.length)
        {
            return Err(HypercoreError::InvalidOperation {
                context: "Upgrade does not satisfy manifest prologue".into(),
            });
        }
        Ok(())
    }

    fn verifier_for_proof(&self, proof: &Proof) -> Result<Verifier, HypercoreError> {
        if let Some(verifier) = self.verifier.as_ref() {
            return Ok(verifier.clone());
        }

        let manifest = proof
            .manifest
            .clone()
            .unwrap_or_else(|| crate::crypto::default_signer_manifest(self.key));
        let hash_matches = crate::crypto::manifest_hash(&manifest)? == self.key;
        let compat = manifest.is_compat(&self.key);
        if !hash_matches && !compat {
            return Err(HypercoreError::InvalidSignature {
                context: "Proof contains an invalid manifest".into(),
            });
        }
        Verifier::new(manifest, self.key, compat, self.legacy)
    }

    /// Verify a proof using no trusted local Merkle node as an anchor.
    ///
    /// Merkle proof reconstruction and authentication are intentionally separate,
    /// matching Hypercore JS: the tree builds the batch, then Core authenticates
    /// the resulting head with the manifest verifier.
    pub fn verify_fully_remote(&self, proof: &Proof) -> Result<VerifiedTree, HypercoreError> {
        let verifier = self.verifier_for_proof(proof)?;
        Self::validate_prologue_upgrade(proof, &verifier)?;
        let changeset = self.tree.verify_fully_remote(proof)?;
        verifier.verify(&changeset, changeset.signature.as_deref().unwrap_or(&[]))?;
        Ok(VerifiedTree::from(&changeset))
    }

    /// Generate the self-contained proof used by Hypercore's tree-node repair path.
    ///
    /// The returned bytes are exactly `fixed32(discoveryKey) || wire.data`, with
    /// request id 0 and the core manifest attached.
    pub async fn generate_remote_proof_for_tree_node(
        &mut self,
        tree_node_index: u64,
    ) -> Result<Vec<u8>, HypercoreError> {
        if tree_node_index > MAX_TREE_INDEX {
            return Err(HypercoreError::InvalidOperation {
                context: "Invalid upgrade".into(),
            });
        }
        let right_span = flat_tree::right_span(tree_node_index);
        if right_span > MAX_TREE_INDEX {
            return Err(HypercoreError::InvalidOperation {
                context: "Invalid upgrade".into(),
            });
        }
        let block_proof_index = right_span / 2;
        let proof = self
            .create_proof_with_manifest(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: block_proof_index + 1,
                }),
                true,
            )
            .await?
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Could not generate fully remote tree proof".into(),
            })?;
        let data = WireData::from_proof(0, proof);
        let mut out = vec![0u8; 32 + data.encoded_size()?];
        out[..32].copy_from_slice(&self.discovery_key());
        let rest = data.encode(&mut out[32..])?;
        debug_assert!(rest.is_empty());
        Ok(out)
    }

    /// Verify and import tree nodes from a fully-remote repair proof.
    ///
    /// As in Hypercore JS repair mode, this writes authenticated tree nodes only;
    /// it does not advance the local head or mark block data as present.
    pub async fn recover_from_remote_proof(
        &mut self,
        remote_proof: &[u8],
    ) -> Result<bool, HypercoreError> {
        // Hypercore enters repair mode before attempting to verify the proof and stays
        // there even when the proof is rejected. Repair mode is a safety property: once
        // recovery is requested, normal append/truncate/replication must not resume until
        // the tree has been repaired through the recovery path.
        self.repair_mode = true;

        if remote_proof.len() < 32 {
            return Err(HypercoreError::BadArgument {
                context: "Remote proof is shorter than its discovery key".into(),
            });
        }
        let discovery_key: [u8; 32] =
            remote_proof[..32]
                .try_into()
                .map_err(|_| HypercoreError::BadArgument {
                    context: "Remote proof discovery key has an invalid length".into(),
                })?;
        if discovery_key != self.discovery_key() {
            return Ok(false);
        }

        let (data, _) = WireData::decode(&remote_proof[32..])?;
        if data.request != 0 {
            return Err(HypercoreError::BadArgument {
                context: "Invalid fully remote proof framing".into(),
            });
        }
        let proof = data.into_proof();

        // The repair helper in JS authenticates against the core's stored auth
        // record, rather than trusting authentication material carried by the
        // remote proof itself.
        let verifier = self
            .verifier
            .clone()
            .ok_or_else(|| HypercoreError::InvalidSignature {
                context: "Cannot recover tree nodes before the core manifest is known".into(),
            })?;
        Self::validate_prologue_upgrade(&proof, &verifier)?;
        let verified = self.tree.verify_fully_remote(&proof)?;
        verifier.verify_fully_remote_recovery(
            &verified,
            verified.signature.as_deref().unwrap_or(&[]),
        )?;
        let Some(upgrade) = proof.upgrade.as_ref() else {
            return Ok(false);
        };
        if upgrade.nodes.is_empty() {
            return Ok(false);
        }

        // The reconstructed batch has now been authenticated by the core verifier.
        // JS writes exactly `p.proof.upgrade.nodes` through one storage write batch.
        // Do not route this through the ordinary Merkle flush: that would consume
        // unrelated pending nodes and mutate in-memory tree state that JS leaves alone.
        let infos = MerkleTree::repair_node_infos(&upgrade.nodes)?;
        #[cfg(feature = "shared-core")]
        self.storage.begin_transaction()?;
        if let Err(error) = self.storage.flush_infos(&infos).await {
            #[cfg(feature = "shared-core")]
            self.storage.rollback_transaction().await?;
            return Err(error);
        }
        #[cfg(feature = "shared-core")]
        if let Err(error) = self.storage.commit_transaction() {
            self.storage.rollback_transaction().await?;
            return Err(error);
        }
        drop(verified);
        Ok(true)
    }

    #[cfg(feature = "replication")]
    async fn authenticate_local_conflict_prefix(
        &mut self,
        length: u64,
    ) -> Result<(), HypercoreError> {
        let proof = self
            .create_proof_with_manifest(
                None,
                None,
                None,
                Some(RequestUpgrade { start: 0, length }),
                false,
            )
            .await?
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Could not create local conflict proof".into(),
            })?;
        self.verify_fully_remote(&proof).map(|_| ())
    }

    #[cfg(feature = "replication")]
    pub(crate) async fn repair_local_conflict_prefix(
        &mut self,
        proof: &Proof,
    ) -> Result<bool, HypercoreError> {
        if !self.repair_mode {
            return Ok(false);
        }
        let Some(upgrade) = proof.upgrade.as_ref() else {
            return Ok(false);
        };
        if upgrade.nodes.is_empty() {
            return Ok(false);
        }

        // Stage authenticated remote roots in-memory first. Do not persist them
        // until they can reproduce and authenticate the local signed prefix; an
        // actual fork must never overwrite local Merkle history while merely
        // checking for a conflict.
        let tree_checkpoint = self.tree.clone();
        self.tree.stage_repair_nodes(&upgrade.nodes);
        if self
            .authenticate_local_conflict_prefix(upgrade.length)
            .await
            .is_err()
        {
            self.tree = tree_checkpoint;
            return Ok(false);
        }

        let infos = match MerkleTree::repair_node_infos(&upgrade.nodes) {
            Ok(infos) => infos,
            Err(error) => {
                self.tree = tree_checkpoint;
                return Err(error);
            }
        };
        // The repair proof changes durable tree records only. Restore every
        // pre-existing in-memory pending node before touching storage so a
        // successful repair cannot accidentally consume an unrelated flush.
        self.tree = tree_checkpoint.clone();
        #[cfg(feature = "shared-core")]
        self.storage.begin_transaction()?;
        if let Err(error) = self.storage.flush_infos(&infos).await {
            #[cfg(feature = "shared-core")]
            self.storage.rollback_transaction().await?;
            return Err(error);
        }
        #[cfg(feature = "shared-core")]
        if let Err(error) = self.storage.commit_transaction() {
            self.storage.rollback_transaction().await?;
            return Err(error);
        }
        Ok(true)
    }

    /// Check an unsolicited same-fork root proof for an authenticated history conflict.
    ///
    /// Hypercore JS uses a boolean return both for "ignore this invalid conflict
    /// proof" and for a real conflict whose side effects have already run. Keep
    /// those states distinct here so callers cannot report a false conflict.
    #[cfg(feature = "replication")]
    async fn persisted_tree_hash(&mut self, length: u64) -> Result<[u8; 32], HypercoreError> {
        let header_tree = HeaderTree {
            fork: self.tree.fork,
            length,
            root_hash: Box::new([]),
            signature: Box::new([]),
        };
        #[cfg(feature = "cache")]
        let no_cache = None;
        let instructions = match MerkleTree::open(
            &header_tree,
            None,
            #[cfg(feature = "cache")]
            &no_cache,
        )? {
            Either::Left(instructions) => instructions,
            Either::Right(tree) => {
                return hypercore_schema::Hash::tree(&tree.roots)
                    .as_bytes()
                    .try_into()
                    .map_err(|_| HypercoreError::InvalidChecksum {
                        context: "Stored tree hash was not 32 bytes".into(),
                    });
            }
        };
        let infos = self.storage.read_infos(&instructions).await?;
        let tree = match MerkleTree::open(
            &header_tree,
            Some(&infos),
            #[cfg(feature = "cache")]
            &no_cache,
        )? {
            Either::Right(tree) => tree,
            Either::Left(_) => {
                return Err(HypercoreError::InvalidOperation {
                    context: "Could not load persisted Merkle roots".into(),
                });
            }
        };
        if length != 0 && tree.roots.is_empty() {
            return Err(HypercoreError::InvalidOperation {
                context: "Persisted Merkle roots are unavailable".into(),
            });
        }
        hypercore_schema::Hash::tree(&tree.roots)
            .as_bytes()
            .try_into()
            .map_err(|_| HypercoreError::InvalidChecksum {
                context: "Stored tree hash was not 32 bytes".into(),
            })
    }

    #[cfg(feature = "replication")]
    pub(crate) async fn check_conflict(
        &mut self,
        proof: &Proof,
    ) -> Result<ConflictCheck, HypercoreError> {
        let Some(upgrade) = proof.upgrade.as_ref() else {
            return Ok(ConflictCheck::NoConflict);
        };
        if proof.fork != self.tree.fork
            || upgrade.length > self.tree.length
            || self.manifest.is_none()
        {
            return Ok(ConflictCheck::NoConflict);
        }

        // A malformed/unverifiable id-0 response is consumed by the conflict
        // path, but it is not evidence that two valid signed histories exist.
        if self.verify_fully_remote(proof).is_err() {
            return Ok(ConflictCheck::Invalid);
        }

        match self
            .authenticate_local_conflict_prefix(upgrade.length)
            .await
        {
            Ok(()) => {}
            Err(HypercoreError::InvalidOperation { .. }) if self.repair_mode => {
                return Ok(ConflictCheck::RepairNeeded);
            }
            Err(_) => return Ok(ConflictCheck::Invalid),
        }

        // Pinned Hypercore compares against roots read directly from storage.
        // Repair mode intentionally keeps the live root set sparse after publication.
        let local_hash = self.persisted_tree_hash(upgrade.length).await?;
        let remote_hash: [u8; 32] = hypercore_schema::Hash::tree(&upgrade.nodes)
            .as_bytes()
            .try_into()
            .map_err(|_| HypercoreError::InvalidChecksum {
                context: "Remote tree hash was not 32 bytes".into(),
            })?;
        if local_hash == remote_hash {
            Ok(ConflictCheck::NoConflict)
        } else {
            // Hypercore 11 freezes the live Core before awaiting the auth-write
            // durability barrier that precedes `conflict`. Its pinned storage
            // schema drops the attempted `frozen` auth field, so the flag itself
            // is intentionally process-local, but the write still has observable
            // failure/ordering semantics.
            self.frozen = true;
            let checkpoint = self.oplog.clone();
            let infos = self.oplog.checkpoint_header(&self.header)?;
            self.persist_oplog_infos(checkpoint, &infos).await?;
            Ok(ConflictCheck::Conflict)
        }
    }

    /// Verify the signed head of a newer fork and initialize common-ancestor discovery.
    #[cfg(feature = "replication")]
    pub(crate) async fn verify_reorg(
        &mut self,
        proof: &Proof,
    ) -> Result<ReorgBatch, HypercoreError> {
        if proof.fork <= self.tree.fork || proof.upgrade.is_none() {
            return Err(HypercoreError::InvalidOperation {
                context: "Expected an upgrade proof for a newer fork".into(),
            });
        }

        let verifier = self.verifier_for_proof(proof)?;
        Self::validate_prologue_upgrade(proof, &verifier)?;

        let mut infos = Vec::new();
        let mut batch = loop {
            let input = (!infos.is_empty()).then_some(infos.as_slice());
            match self.tree.verify_reorg(proof, input)? {
                Either::Right(batch) => break batch,
                Either::Left(instructions) => {
                    infos.extend(self.storage.read_infos_to_vec(&instructions).await?);
                }
            }
        };

        verifier.verify(
            &batch.changeset,
            batch.changeset.signature.as_deref().unwrap_or(&[]),
        )?;
        batch.changeset.hash = Some(batch.changeset.hash());

        if self.manifest.is_none()
            && let Some(manifest) = proof.manifest.as_ref()
        {
            let strict = crate::crypto::manifest_hash(manifest)? == self.key;
            let compat = !strict && manifest.is_compat(&self.key);
            self.install_manifest(manifest.clone(), compat).await?;
        }

        Ok(batch)
    }

    /// Refine a verified reorg with one requested hash proof.
    #[cfg(feature = "replication")]
    pub(crate) async fn update_reorg(
        &mut self,
        batch: &mut ReorgBatch,
        proof: &Proof,
    ) -> Result<bool, HypercoreError> {
        if proof.fork != batch.changeset.fork {
            return Ok(false);
        }

        let mut infos = Vec::new();
        loop {
            let input = (!infos.is_empty()).then_some(infos.as_slice());
            match self.tree.update_reorg(batch, proof, input)? {
                Either::Right(updated) => return Ok(updated),
                Either::Left(instructions) => {
                    infos.extend(self.storage.read_infos_to_vec(&instructions).await?);
                }
            }
        }
    }

    /// Atomically replace the divergent suffix with a fully verified reorg batch.
    #[cfg(feature = "replication")]
    pub(crate) async fn apply_reorg(&mut self, batch: ReorgBatch) -> Result<bool, HypercoreError> {
        if !batch.finished() || !self.tree.commitable(&batch.changeset) {
            return Ok(false);
        }

        let changeset = batch.changeset;
        let old_length = self.tree.length;
        let old_byte_length = self.tree.byte_length;
        let ancestors = changeset.ancestors;

        let data_clear = if ancestors < old_length {
            let clear_offset = self.byte_offset(ancestors).await?;
            Some((clear_offset, old_byte_length.saturating_sub(clear_offset)))
        } else {
            None
        };

        let drop = BitfieldUpdate {
            drop: true,
            start: ancestors,
            length: old_length.saturating_sub(ancestors),
        };
        let oplog_checkpoint = self.oplog.clone();
        let outcome = self.oplog.append_changeset(
            &changeset,
            (drop.length > 0).then_some(drop.clone()),
            false,
            &self.header,
        )?;
        self.persist_oplog_infos(oplog_checkpoint, &outcome.infos_to_flush)
            .await?;
        self.header.tree = outcome.tree;

        if drop.length > 0 {
            self.bitfield.update(&drop)?;
        }
        if ancestors < self.header.hints.contiguous_length {
            self.header.hints.contiguous_length = ancestors;
            self.header.hints.remote_contiguous_length = self
                .header
                .hints
                .remote_contiguous_length
                .min(changeset.length);
        }

        self.tree.commit(changeset)?;
        // Do not destroy the currently authoritative packed suffix until the replacement
        // reorg has been journaled and published in memory. If this cleanup fails, the
        // extra old bytes are unreachable but the logical core remains coherent.
        if let Some((clear_offset, clear_length)) = data_clear {
            self.clear_block_values(ancestors, old_length, clear_offset, clear_length)
                .await?;
        }
        self.flush_bitfield_and_tree_and_oplog(false).await?;

        #[cfg(feature = "shared-core")]
        self.lower_snapshot_reorg_limits(ancestors);

        #[cfg(feature = "replication")]
        {
            let _ = self.events.send(crate::replication::events::DataUpgrade {});
            if drop.length > 0 {
                let _ = self
                    .events
                    .send(crate::replication::events::Have::from(&drop));
            }
            self.emit_group_update();
        }

        Ok(true)
    }

    /// Verify and apply proof received from peer, returns true if changed, false if not
    /// possible to apply.
    #[instrument(skip_all)]
    pub async fn verify_and_apply_proof(&mut self, proof: &Proof) -> Result<bool, HypercoreError> {
        self.ensure_open()?;
        if proof.fork != self.tree.fork {
            return Ok(false);
        }

        // A key-addressed core may not know its manifest yet. Hypercore JS verifies such
        // proofs with the proof manifest, or with the legacy single-signer manifest when
        // the peer omits one. Only a strict manifest-hash match is persisted below.
        let learned_manifest = self.manifest.is_none() && proof.manifest.is_some();
        // MerkleTree.verifyUpgrade enforces the prologue's request-shape rule
        // before any possible downgrade. The proof manifest is relevant here even
        // if the resulting batch later becomes shared.
        let verifier_for_shape = self.verifier_for_proof(proof)?;
        Self::validate_prologue_upgrade(proof, &verifier_for_shape)?;
        let mut changeset = self.verify_proof(proof).await?;

        if changeset.upgraded
            && changeset.length <= self.tree.length
            && !self.downgrade_changeset(&mut changeset).await?
        {
            return Ok(false);
        }

        if !self.tree.commitable(&changeset) {
            return Ok(false);
        }

        if changeset.upgraded {
            verifier_for_shape.verify(&changeset, changeset.signature.as_deref().unwrap_or(&[]))?;
            changeset.hash = Some(changeset.hash());
        } else if learned_manifest {
            // Shared proofs are authenticated by an existing local Merkle root, but
            // JS still refuses to persist a supplied manifest whose hash is not the
            // core key. Compat manifests are not persisted on this path.
            let manifest =
                proof
                    .manifest
                    .as_ref()
                    .ok_or_else(|| HypercoreError::InvalidOperation {
                        context: "Proof learned a manifest without carrying one".into(),
                    })?;
            if crate::crypto::manifest_hash(manifest)? != self.key {
                return Err(HypercoreError::InvalidChecksum {
                    context: "Manifest hash does not match core key".into(),
                });
            }
        }

        // Hypercore JS persists authentication and the tree mutation in one storage
        // transaction. Rust uses an oplog plus separate stores, so preserve the same
        // crash invariant by materializing a newly learned manifest before journaling a
        // tree upgrade that depends on it. A crash can then leave auth without the proof,
        // but never an unverifiable proof without its auth record.
        if learned_manifest && let Some(manifest) = proof.manifest.as_ref() {
            let strict = crate::crypto::manifest_hash(manifest)? == self.key;
            if strict || (changeset.upgraded && manifest.is_compat(&self.key)) {
                self.install_manifest(manifest.clone(), !strict).await?;
            }
        }

        // In javascript there's _verifyExclusive and _verifyShared based on changeset.upgraded, but
        // here we do only one. _verifyShared groups together many subsequent changesets into a single
        // oplog push, and then flushes in the end only for the whole group.
        let bitfield_update: Option<BitfieldUpdate> = if let Some(block) = &proof.block.as_ref() {
            let Some(block_value) = block.value.as_deref() else {
                // `DataBlock::value = None` can only come from a caller-built Rust
                // proof. Wire decoding always preserves a zero-length block as
                // `Some(Vec::new())`, matching Hypercore JS `c.buffer`.
                return Ok(false);
            };
            let byte_offset =
                match self
                    .tree
                    .byte_offset_in_changeset(block.index, &changeset, None)?
                {
                    Either::Right(value) => value,
                    Either::Left(instructions) => {
                        let infos = self.storage.read_infos_to_vec(&instructions).await?;
                        match self.tree.byte_offset_in_changeset(
                            block.index,
                            &changeset,
                            Some(&infos),
                        )? {
                            Either::Right(value) => value,
                            Either::Left(_) => {
                                return Err(HypercoreError::InvalidOperation {
                                    context: format!(
                                        "Could not read offset for index {} from tree",
                                        block.index
                                    ),
                                });
                            }
                        }
                    }
                };

            // Write the value to the block store
            self.persist_block_value(block.index, block_value, byte_offset)
                .await?;

            // Return a bitfield update for the given value
            Some(BitfieldUpdate {
                drop: false,
                start: block.index,
                length: 1,
            })
        } else {
            // Only from DataBlock can there be changes to the bitfield
            None
        };

        // Append the changeset to the Oplog
        let oplog_checkpoint = self.oplog.clone();
        let outcome = self.oplog.append_changeset(
            &changeset,
            bitfield_update.clone(),
            false,
            &self.header,
        )?;
        self.persist_oplog_infos(oplog_checkpoint, &outcome.infos_to_flush)
            .await?;
        self.header.tree = outcome.tree;

        if let Some(bitfield_update) = &bitfield_update {
            // Write to bitfield
            self.bitfield.update(bitfield_update)?;

            // Contiguous length is known only now
            update_contiguous_length(&mut self.header, &self.bitfield, bitfield_update)?;
        }

        // Commit changeset to in-memory tree
        self.tree.commit(changeset)?;

        // Now ready to flush
        if self.should_flush_bitfield_and_tree_and_oplog() {
            self.flush_bitfield_and_tree_and_oplog(false).await?;
        }

        #[cfg(feature = "replication")]
        {
            if proof.upgrade.is_some() {
                // Notify replicator if we received an authenticated head upgrade.
                let _ = self.events.send(crate::replication::events::DataUpgrade {});
                self.emit_group_update();
            }

            // Notify replicator if we receieved a bitfield update
            if let Some(ref bitfield) = bitfield_update {
                let _ = self
                    .events
                    .send(crate::replication::events::Have::from(bitfield));
            }
        }
        Ok(true)
    }

    /// Used to fill the nodes field of a `RequestBlock` during
    /// synchronization.
    #[instrument(err, skip(self))]
    pub async fn missing_nodes(&mut self, index: u64) -> Result<u64, HypercoreError> {
        self.ensure_open()?;
        // Hypercore JS asks the Merkle tree about `2 * index`, but the tree returns zero
        // before touching storage whenever the requested block lies outside the current
        // head. Preserve that ordering so huge out-of-range indexes do not fail merely
        // because their packed Merkle/storage address would be unrepresentable here.
        if index >= self.tree.length {
            return Ok(0);
        }
        let merkle_tree_index =
            index
                .checked_mul(2)
                .ok_or_else(|| HypercoreError::BadArgument {
                    context: "Missing-nodes block index overflow".into(),
                })?;
        self.missing_nodes_from_merkle_tree_index(merkle_tree_index)
            .await
    }

    /// Get missing nodes using a merkle tree index. Advanced variant of missing_nodex
    /// that allow for special cases of searching directly from the merkle tree.
    #[instrument(err, skip(self))]
    pub async fn missing_nodes_from_merkle_tree_index(
        &mut self,
        merkle_tree_index: u64,
    ) -> Result<u64, HypercoreError> {
        match self.tree.missing_nodes(merkle_tree_index, None)? {
            Either::Right(value) => Ok(value),
            Either::Left(instructions) => {
                let mut instructions = instructions;
                let mut infos: Vec<StoreInfo> = vec![];
                loop {
                    infos.extend(self.storage.read_infos_to_vec(&instructions).await?);
                    match self.tree.missing_nodes(merkle_tree_index, Some(&infos))? {
                        Either::Right(value) => {
                            return Ok(value);
                        }
                        Either::Left(new_instructions) => {
                            instructions = new_instructions;
                        }
                    }
                }
            }
        }
    }

    /// Makes the hypercore read-only by deleting the secret key. Returns true if the
    /// hypercore was changed, false if the hypercore was already read-only. This is useful
    /// in scenarios where a hypercore should be made immutable after initial values have
    /// been stored.
    #[instrument(err, skip_all)]
    pub async fn make_read_only(&mut self) -> Result<bool, HypercoreError> {
        self.ensure_open()?;
        let Some(key_pair) = self.key_pair.as_ref() else {
            self.writable = false;
            return Ok(false);
        };
        if key_pair.secret.is_none() {
            self.writable = false;
            return Ok(false);
        }

        let key_pair_checkpoint = self.key_pair.clone();
        let header_key_pair_checkpoint = self.header.key_pair.clone();
        let writable_checkpoint = self.writable;

        let key_pair = self
            .key_pair
            .as_mut()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Writable core lost its key pair during key-pair removal".into(),
            })?;
        key_pair.secret = None;
        // Hypercore 11 oplog headers only carry `keyPair` when the writable
        // secret is present. Keep the public-only pair in this Rust session, but
        // remove the persisted key-pair record entirely.
        self.header.key_pair = None;
        self.writable = false;
        // Clear both header slots so the secret cannot survive in the stale slot.
        if let Err(error) = self.flush_bitfield_and_tree_and_oplog(true).await {
            self.key_pair = key_pair_checkpoint;
            self.header.key_pair = header_key_pair_checkpoint;
            self.writable = writable_checkpoint;
            return Err(error);
        }
        Ok(true)
    }

    async fn tree_storage_node(
        &mut self,
        index: u64,
    ) -> Result<Option<hypercore_schema::Node>, HypercoreError> {
        match self.tree.storage_node(index, None)? {
            Either::Right(node) => Ok(node),
            Either::Left(mut instruction) => loop {
                let infos = self.storage.read_infos_to_vec(&[instruction]).await?;
                match self.tree.storage_node(index, Some(&infos))? {
                    Either::Right(node) => return Ok(node),
                    Either::Left(next) => instruction = next,
                }
            },
        }
    }

    async fn byte_offset(&mut self, index: u64) -> Result<u64, HypercoreError> {
        if index == self.tree.length {
            return Ok(self.tree.byte_length);
        }
        match self.tree.byte_offset(index, None)? {
            Either::Right(value) => Ok(value),
            Either::Left(mut instructions) => {
                let mut infos = Vec::new();
                loop {
                    infos.extend(self.storage.read_infos_to_vec(&instructions).await?);
                    match self.tree.byte_offset(index, Some(&infos))? {
                        Either::Right(value) => return Ok(value),
                        Either::Left(next) => instructions = next,
                    }
                }
            }
        }
    }

    async fn changeset_at(
        &mut self,
        length: u64,
        fork: u64,
    ) -> Result<MerkleTreeChangeset, HypercoreError> {
        if length == self.tree.length {
            let mut changeset = self.tree.changeset();
            changeset.fork = fork;
            return Ok(changeset);
        }
        match self.tree.truncate(length, fork, None)? {
            Either::Right(value) => Ok(value),
            Either::Left(mut instructions) => {
                let mut infos = Vec::new();
                loop {
                    infos.extend(self.storage.read_infos_to_vec(&instructions).await?);
                    match self.tree.truncate(length, fork, Some(&infos))? {
                        Either::Right(value) => return Ok(value),
                        Either::Left(next) => instructions = next,
                    }
                }
            }
        }
    }

    async fn byte_range(
        &mut self,
        index: u64,
        initial_infos: Option<&[StoreInfo]>,
    ) -> Result<NodeByteRange, HypercoreError> {
        match self.tree.byte_range(index, initial_infos)? {
            Either::Right(value) => Ok(value),
            Either::Left(instructions) => {
                let mut instructions = instructions;
                let mut infos: Vec<StoreInfo> = vec![];
                loop {
                    infos.extend(self.storage.read_infos_to_vec(&instructions).await?);
                    match self.tree.byte_range(index, Some(&infos))? {
                        Either::Right(value) => {
                            return Ok(value);
                        }
                        Either::Left(new_instructions) => {
                            instructions = new_instructions;
                        }
                    }
                }
            }
        }
    }

    async fn create_valueless_proof(
        &mut self,
        block: Option<RequestBlock>,
        hash: Option<RequestBlock>,
        seek: Option<RequestSeek>,
        upgrade: Option<RequestUpgrade>,
    ) -> Result<ValuelessProof, HypercoreError> {
        match self.tree.create_valueless_proof(
            block.as_ref(),
            hash.as_ref(),
            seek.as_ref(),
            upgrade.as_ref(),
            None,
        )? {
            Either::Right(value) => Ok(value),
            Either::Left(instructions) => {
                let mut instructions = instructions;
                let mut infos: Vec<StoreInfo> = vec![];
                loop {
                    infos.extend(self.storage.read_infos_to_vec(&instructions).await?);
                    match self.tree.create_valueless_proof(
                        block.as_ref(),
                        hash.as_ref(),
                        seek.as_ref(),
                        upgrade.as_ref(),
                        Some(&infos),
                    )? {
                        Either::Right(value) => {
                            return Ok(value);
                        }
                        Either::Left(new_instructions) => {
                            instructions = new_instructions;
                        }
                    }
                }
            }
        }
    }

    /// Verify a proof received from a peer. Returns a changeset that should be
    /// applied.
    async fn verify_proof(&mut self, proof: &Proof) -> Result<MerkleTreeChangeset, HypercoreError> {
        match self.tree.verify_proof(proof, None)? {
            Either::Right(value) => Ok(value),
            Either::Left(instructions) => {
                let infos = self.storage.read_infos_to_vec(&instructions).await?;
                match self.tree.verify_proof(proof, Some(&infos))? {
                    Either::Right(value) => Ok(value),
                    Either::Left(_) => Err(HypercoreError::InvalidOperation {
                        context: "Could not verify proof from tree".to_string(),
                    }),
                }
            }
        }
    }

    async fn downgrade_changeset(
        &mut self,
        changeset: &mut MerkleTreeChangeset,
    ) -> Result<bool, HypercoreError> {
        match self.tree.downgrade(changeset, None)? {
            Either::Right(value) => Ok(value),
            Either::Left(instructions) => {
                let infos = self.storage.read_infos_to_vec(&instructions).await?;
                match self.tree.downgrade(changeset, Some(&infos))? {
                    Either::Right(value) => Ok(value),
                    Either::Left(_) => Err(HypercoreError::InvalidOperation {
                        context: "Could not read roots needed to downgrade proof".into(),
                    }),
                }
            }
        }
    }

    /// Persist all pending bitfield, Merkle-tree, and oplog state immediately.
    pub async fn flush(&mut self) -> Result<(), HypercoreError> {
        self.flush_bitfield_and_tree_and_oplog(false).await
    }

    fn should_flush_bitfield_and_tree_and_oplog(&mut self) -> bool {
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if self.storage.is_corestore() {
            // The Corestore adapter coalesces the data/oplog/tree/bitfield
            // RandomAccess compatibility writes into one RocksDB batch at this
            // final header checkpoint. Never leave an oplog-only mutation
            // pending across public operations.
            return true;
        }
        if self.skip_flush_count == 0
            || self.oplog.entries_byte_length >= MAX_OPLOG_ENTRIES_BYTE_SIZE
        {
            self.skip_flush_count = 3;
            true
        } else {
            self.skip_flush_count -= 1;
            false
        }
    }

    async fn persist_oplog_infos(
        &mut self,
        checkpoint: Oplog,
        infos: &[StoreInfo],
    ) -> Result<(), HypercoreError> {
        if let Err(error) = self.storage.flush_infos(infos).await {
            // Oplog entry offsets and header-generation bits are advanced while the
            // write batch is being prepared. If persistence fails, restore those
            // counters so the next operation retries at the exact same offsets.
            self.oplog = checkpoint;
            return Err(error);
        }
        Ok(())
    }

    async fn flush_bitfield_and_tree_and_oplog(
        &mut self,
        clear_traces: bool,
    ) -> Result<(), HypercoreError> {
        // `flush()` on these in-memory structures consumes their pending queues before
        // the corresponding storage writes happen. Preserve checkpoints so a failed I/O
        // does not make a retry skip dirty bitfield pages, tree nodes, truncations, or an
        // oplog header rotation that never actually reached storage.
        let bitfield_checkpoint = self.bitfield.flush_checkpoint();
        let tree_checkpoint = self.tree.take_flush_checkpoint();
        let oplog_checkpoint = self.oplog.clone();

        let result = async {
            let infos = self.bitfield.flush();
            self.storage.flush_infos(&infos).await?;
            let infos = MerkleTree::encode_flush_checkpoint(&tree_checkpoint)?;
            self.storage.flush_infos(&infos).await?;
            let infos = self.oplog.flush(&self.header, clear_traces)?;
            self.storage.flush_infos(&infos).await?;
            Ok(())
        }
        .await;

        if let Err(error) = result {
            self.bitfield.restore_flush_checkpoint(bitfield_checkpoint);
            self.tree.restore_flush_checkpoint(tree_checkpoint);
            self.oplog = oplog_checkpoint;
            return Err(error);
        }
        Ok(())
    }
}

fn update_contiguous_length(
    header: &mut Header,
    bitfield: &Bitfield,
    bitfield_update: &BitfieldUpdate,
) -> Result<(), HypercoreError> {
    let end = bitfield_update.start + bitfield_update.length;
    let mut c = header.hints.contiguous_length;
    if bitfield_update.drop {
        if c <= end && c > bitfield_update.start {
            c = bitfield_update.start;
        }
    } else if c <= end && c >= bitfield_update.start {
        c = end;
        while bitfield.get(c)? {
            c += 1;
        }
    }

    if c != header.hints.contiguous_length {
        header.hints.contiguous_length = c;
    }
    Ok(())
}

fn repair_contiguous_length(
    header: &mut Header,
    bitfield: &Bitfield,
    tree_length: u64,
) -> Result<bool, HypercoreError> {
    let contiguous_length = bitfield
        .index_of(false, 0)?
        .unwrap_or(tree_length)
        .min(tree_length);
    if header.hints.contiguous_length == contiguous_length {
        return Ok(false);
    }
    header.hints.contiguous_length = contiguous_length;
    Ok(true)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::HypercoreBuilder;

    #[test]
    fn compatibility_profile_defaults_to_pinned_11_35_4_and_keeps_legacy_aliases() {
        assert_eq!(
            CompatibilityProfile::default(),
            CompatibilityProfile::Js11_35_4Strict
        );
        assert!(CompatibilityProfile::Js11_35_4Strict.js_11_35_2_strict());
        assert!(CompatibilityProfile::Js11_35_3Strict.js_11_35_2_strict());
        assert!(CompatibilityProfile::Js11_35_2Strict.js_11_35_2_strict());
        assert!(CompatibilityProfile::Js11_35_1Strict.js_11_35_2_strict());
        assert!(!CompatibilityProfile::Corrected.js_11_35_2_strict());
    }

    #[test]
    fn empty_storage_uses_js_storage_empty_code() {
        assert_eq!(
            HypercoreError::EmptyStorage {
                store: crate::Store::Oplog,
            }
            .code(),
            "STORAGE_EMPTY"
        );
    }

    #[async_std::test]
    async fn builder_user_data_matches_constructor_option_and_last_write_wins()
    -> Result<(), HypercoreError> {
        let storage = Storage::new_memory().await?;
        let mut core = crate::HypercoreBuilder::new(storage)
            .user_data("one", b"first")
            .user_data("one", b"second")
            .user_data("two", b"other")
            .build()
            .await?;

        assert_eq!(
            core.get_user_data("one").await?.as_deref(),
            Some(b"second".as_slice())
        );
        assert_eq!(
            core.get_user_data("two").await?.as_deref(),
            Some(b"other".as_slice())
        );
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[cfg(any(feature = "tokio", feature = "async-std"))]
    #[cfg_attr(feature = "tokio", tokio::test)]
    #[cfg_attr(all(not(feature = "tokio"), feature = "async-std"), async_std::test)]
    async fn builder_user_data_merges_with_persisted_entries_on_reopen()
    -> Result<(), HypercoreError> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("constructor-user-data");

        let storage = Storage::new_disk(&path, false).await?;
        let mut first = crate::HypercoreBuilder::new(storage)
            .user_data("hello", b"world")
            .build()
            .await?;
        let key = *first.key();
        first.close().await?;

        let storage = Storage::new_disk(&path, false).await?;
        let mut reopened = crate::HypercoreBuilder::new(storage)
            .key(key)
            .open(true)
            .user_data("other", b"another")
            .build()
            .await?;
        assert_eq!(
            reopened.get_user_data("hello").await?.as_deref(),
            Some(b"world".as_slice())
        );
        assert_eq!(
            reopened.get_user_data("other").await?.as_deref(),
            Some(b"another".as_slice())
        );
        reopened.close().await?;
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[cfg(any(feature = "tokio", feature = "async-std"))]
    #[cfg_attr(feature = "tokio", tokio::test)]
    #[cfg_attr(all(not(feature = "tokio"), feature = "async-std"), async_std::test)]
    async fn overwrite_replaces_existing_disk_core() -> Result<(), HypercoreError> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("overwrite-core");

        let storage = Storage::new_disk(&path, false).await?;
        let mut original = crate::HypercoreBuilder::new(storage).build().await?;
        original.append(b"old").await?;
        let old_key = *original.key();
        original.close().await?;

        let storage = Storage::new_disk(&path, false).await?;
        let mut replacement = crate::HypercoreBuilder::new(storage)
            .overwrite(true)
            .build()
            .await?;
        assert_ne!(*replacement.key(), old_key);
        assert_eq!(replacement.length(), 0);
        assert_eq!(replacement.get(0).await?, None);
        let replacement_key = *replacement.key();
        replacement.close().await?;

        let storage = Storage::new_disk(&path, false).await?;
        let mut reopened = crate::HypercoreBuilder::new(storage)
            .key(replacement_key)
            .open(true)
            .build()
            .await?;
        assert_eq!(reopened.length(), 0);
        assert_eq!(*reopened.key(), replacement_key);
        reopened.close().await?;
        Ok(())
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    #[async_std::test]
    async fn overwrite_rebinds_corestore_to_replacement_discovery_key() -> Result<(), HypercoreError>
    {
        let temp = tempfile::tempdir()?;
        let handle = crate::CorestoreHandle::open(temp.path())?;

        let storage = Storage::new_corestore(&handle, None).await?;
        let mut original = crate::HypercoreBuilder::new(storage).build().await?;
        original.append(b"old-corestore").await?;
        let old_discovery_key = original.discovery_key();
        original.close().await?;

        let storage = Storage::new_corestore(&handle, Some(old_discovery_key)).await?;
        let mut replacement = crate::HypercoreBuilder::new(storage)
            .overwrite(true)
            .build()
            .await?;
        let replacement_key = *replacement.key();
        let replacement_discovery_key = replacement.discovery_key();
        assert_ne!(replacement_discovery_key, old_discovery_key);
        assert_eq!(replacement.length(), 0);
        replacement.close().await?;

        assert!(!handle.has_core(old_discovery_key, false)?);
        assert!(handle.has_core(replacement_discovery_key, false)?);
        let storage = Storage::new_corestore(&handle, Some(replacement_discovery_key)).await?;
        let mut reopened = crate::HypercoreBuilder::new(storage)
            .key(replacement_key)
            .open(true)
            .build()
            .await?;
        assert_eq!(reopened.length(), 0);
        reopened.close().await?;
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[cfg(any(feature = "tokio", feature = "async-std"))]
    #[cfg_attr(feature = "tokio", tokio::test)]
    #[cfg_attr(all(not(feature = "tokio"), feature = "async-std"), async_std::test)]
    async fn force_only_overwrites_on_explicit_key_mismatch() -> Result<(), HypercoreError> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("force-core");

        let storage = Storage::new_disk(&path, false).await?;
        let mut original = crate::HypercoreBuilder::new(storage).build().await?;
        original.append(b"kept").await?;
        let old_key = *original.key();
        original.close().await?;

        let storage = Storage::new_disk(&path, false).await?;
        let mut matching = crate::HypercoreBuilder::new(storage)
            .key(old_key)
            .force(true)
            .build()
            .await?;
        assert_eq!(matching.length(), 1);
        assert_eq!(matching.get(0).await?.as_deref(), Some(b"kept".as_slice()));
        matching.close().await?;

        let replacement_key = [0x5a; 32];
        let storage = Storage::new_disk(&path, false).await?;
        let mut replacement = crate::HypercoreBuilder::new(storage)
            .key(replacement_key)
            .force(true)
            .build()
            .await?;
        assert_eq!(*replacement.key(), replacement_key);
        assert_eq!(replacement.length(), 0);
        assert_eq!(replacement.get(0).await?, None);
        replacement.close().await?;
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[cfg(any(feature = "tokio", feature = "async-std"))]
    #[cfg_attr(feature = "tokio", tokio::test)]
    #[cfg_attr(all(not(feature = "tokio"), feature = "async-std"), async_std::test)]
    async fn overwrite_with_open_existing_is_non_destructive_storage_empty()
    -> Result<(), HypercoreError> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("open-overwrite-core");

        let storage = Storage::new_disk(&path, false).await?;
        let mut original = crate::HypercoreBuilder::new(storage).build().await?;
        original.append(b"survives").await?;
        let old_key = *original.key();
        original.close().await?;

        let storage = Storage::new_disk(&path, false).await?;
        let error = crate::HypercoreBuilder::new(storage)
            .open(true)
            .overwrite(true)
            .build()
            .await
            .expect_err("createIfMissing=false plus overwrite must reject");
        assert_eq!(error.code(), "STORAGE_EMPTY");

        let storage = Storage::new_disk(&path, false).await?;
        let mut reopened = crate::HypercoreBuilder::new(storage)
            .key(old_key)
            .open(true)
            .build()
            .await?;
        assert_eq!(reopened.length(), 1);
        assert_eq!(
            reopened.get(0).await?.as_deref(),
            Some(b"survives".as_slice())
        );
        reopened.close().await?;
        Ok(())
    }

    #[async_std::test]
    async fn failed_oplog_append_write_restores_entry_offset_for_retry()
    -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(0).await?;
        let before_entries = hypercore.oplog.entries_length;
        let before_bytes = hypercore.oplog.entries_byte_length;

        // append writes block data first, then writes the oplog entry. Fail that
        // second storage flush after the oplog has prepared and advanced its offset.
        hypercore.storage.fail_flush_after_for_test(1);
        assert!(hypercore.append(b"retry me").await.is_err());
        assert_eq!(hypercore.length(), 0);
        assert_eq!(hypercore.oplog.entries_length, before_entries);
        assert_eq!(hypercore.oplog.entries_byte_length, before_bytes);

        hypercore.append(b"retry me").await?;
        assert_eq!(hypercore.length(), 1);
        assert_eq!(hypercore.get(0).await?, Some(b"retry me".to_vec()));
        Ok(())
    }

    #[cfg(feature = "shared-core")]
    #[async_std::test]
    async fn fifth_large_append_batches_tree_writes_and_reopens_exact_blocks()
    -> Result<(), HypercoreError> {
        let mut core = create_hypercore_with_data(0).await?;
        core.storage.start_journal();
        for tag in 0u8..5 {
            let payload = vec![tag; 64 * 1024];
            core.append_batch([payload.as_slice(); 32]).await?;
            let writes = core.storage.take_journal_contents();
            let tree_writes: Vec<_> = writes
                .iter()
                .filter(|info| info.store == crate::Store::Tree && !info.miss)
                .collect();
            if tag == 0 {
                assert!(!tree_writes.is_empty());
            } else if tag < 4 {
                assert!(tree_writes.is_empty(), "intermediate appends use the oplog");
            } else {
                // The fifth 2 MiB append checkpoints 255 dirty nodes, spanning
                // two runs separated by the absent flat-tree node at index 255.
                assert_eq!(tree_writes.len(), 2, "avoid one durable sync per node");
                assert_eq!(
                    tree_writes
                        .iter()
                        .map(|info| info.data.as_ref().unwrap().len())
                        .sum::<usize>(),
                    255 * 40
                );
            }
        }
        let key = *core.key();
        let storage = core.storage.clone_memory().await?;
        let mut reopened = HypercoreBuilder::new(storage)
            .key(key)
            .open(true)
            .build()
            .await?;
        assert_eq!(reopened.length(), 160);
        for tag in 0u8..5 {
            let expected = vec![tag; 64 * 1024];
            for index in u64::from(tag) * 32..u64::from(tag + 1) * 32 {
                assert_eq!(
                    reopened.get(index).await?.as_deref(),
                    Some(expected.as_slice())
                );
            }
        }
        Ok(())
    }

    #[cfg(feature = "shared-core")]
    #[async_std::test]
    async fn failed_batched_tree_checkpoint_retries_nodes_before_oplog_rotation()
    -> Result<(), HypercoreError> {
        let mut core = create_hypercore_with_data(0).await?;
        core.append_batch([b"first".as_slice(); 32]).await?;
        core.append_batch([b"second".as_slice(); 32]).await?;
        core.storage.start_journal();

        // Persist bitfield pages, then fail the tree write. The moved tree
        // checkpoint must remain available for a retry before clearing the oplog.
        core.storage.fail_flush_after_for_test(1);
        assert!(core.flush().await.is_err());
        core.storage.take_journal_contents();
        core.flush().await?;
        let writes = core.storage.take_journal_contents();
        let tree_writes: Vec<_> = writes
            .iter()
            .filter(|info| info.store == crate::Store::Tree && !info.miss)
            .collect();
        assert_eq!(
            tree_writes.len(),
            1,
            "retry must preserve the full adjacent run"
        );
        assert_eq!(tree_writes[0].index, 63 * 40);
        assert_eq!(tree_writes[0].data.as_ref().unwrap().len(), 64 * 40);

        let key = *core.key();
        let storage = core.storage.clone_memory().await?;
        let mut reopened = HypercoreBuilder::new(storage)
            .key(key)
            .open(true)
            .build()
            .await?;
        assert_eq!(reopened.length(), 64);
        for index in 0..64 {
            let expected = if index < 32 {
                b"first".as_slice()
            } else {
                b"second".as_slice()
            };
            assert_eq!(reopened.get(index).await?.as_deref(), Some(expected));
        }
        Ok(())
    }

    #[async_std::test]
    async fn failed_checkpoint_flush_keeps_dirty_bitfield_for_retry() -> Result<(), HypercoreError>
    {
        let mut hypercore = create_hypercore_with_data(2).await?;

        // The second append is still represented by oplog traces plus dirty tree/bitfield
        // state. Fail the first persistence step of a checkpoint. A retry must rewrite the
        // consumed dirty bitfield page before rotating away those oplog traces.
        hypercore.storage.fail_flush_after_for_test(0);
        assert!(hypercore.flush().await.is_err());
        hypercore.flush().await?;

        let key = *hypercore.key();
        let storage = hypercore.storage.clone_memory().await?;
        let mut options = HypercoreOptions::new();
        options.key = Some(key);
        options.open = true;
        options.writable = false;
        let mut reopened = Hypercore::new(storage, options).await?;
        assert_eq!(reopened.length(), 2);
        assert_eq!(reopened.get(0).await?, Some(b"#0".to_vec()));
        assert_eq!(reopened.get(1).await?, Some(b"#1".to_vec()));
        Ok(())
    }

    #[async_std::test]
    async fn failed_mark_write_can_be_retried_without_losing_dirty_state()
    -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(1).await?;
        hypercore.storage.fail_flush_after_for_test(0);
        assert!(hypercore.mark_block(0, 1).await.is_err());

        hypercore.mark_block(0, 1).await?;
        let key = *hypercore.key();
        let storage = hypercore.storage.clone_memory().await?;
        let mut options = HypercoreOptions::new();
        options.key = Some(key);
        options.open = true;
        options.writable = false;
        let reopened = Hypercore::new(storage, options).await?;
        assert!(reopened.marks.get(0)?);
        Ok(())
    }

    #[async_std::test]
    async fn failed_user_data_header_flush_rolls_back_live_value() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(1).await?;
        hypercore.storage.fail_flush_after_for_test(0);

        assert!(
            hypercore
                .set_user_data("key", Some(b"value".to_vec()))
                .await
                .is_err()
        );
        assert_eq!(hypercore.get_user_data("key").await?, None);

        hypercore
            .set_user_data("key", Some(b"value".to_vec()))
            .await?;
        assert_eq!(
            hypercore.get_user_data("key").await?,
            Some(b"value".to_vec())
        );

        let key = *hypercore.key();
        let storage = hypercore.storage.clone_memory().await?;
        let mut options = HypercoreOptions::new();
        options.key = Some(key);
        options.open = true;
        options.writable = false;
        let mut reopened = Hypercore::new(storage, options).await?;
        assert_eq!(
            reopened.get_user_data("key").await?,
            Some(b"value".to_vec())
        );
        Ok(())
    }

    #[async_std::test]
    async fn failed_make_read_only_can_be_retried() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(1).await?;
        assert!(hypercore.writable());
        assert!(
            hypercore
                .key_pair
                .as_ref()
                .and_then(|pair| pair.secret.as_ref())
                .is_some()
        );

        hypercore.storage.fail_flush_after_for_test(0);
        assert!(hypercore.make_read_only().await.is_err());
        assert!(hypercore.writable());
        assert!(
            hypercore
                .key_pair
                .as_ref()
                .and_then(|pair| pair.secret.as_ref())
                .is_some()
        );

        assert!(hypercore.make_read_only().await?);
        assert!(!hypercore.writable());
        assert!(
            hypercore
                .key_pair
                .as_ref()
                .and_then(|pair| pair.secret.as_ref())
                .is_none()
        );
        assert!(hypercore.header.key_pair.is_none());
        Ok(())
    }

    #[async_std::test]
    async fn failed_manifest_install_rolls_back_for_retry() -> Result<(), HypercoreError> {
        let source = create_hypercore_with_data(1).await?;
        let manifest = source.manifest().cloned().expect("source manifest");
        let storage = Storage::new_memory().await?;
        let mut receiver = Hypercore::new(
            storage,
            HypercoreOptions {
                key: Some(*source.key()),
                open: false,
                writable: false,
                ..HypercoreOptions::new()
            },
        )
        .await?;
        assert!(receiver.manifest().is_none());

        receiver.storage.fail_flush_after_for_test(0);
        assert!(receiver.set_manifest(manifest.clone()).await.is_err());
        assert!(receiver.manifest().is_none());

        assert!(receiver.set_manifest(manifest.clone()).await?);
        assert_eq!(receiver.manifest(), Some(&manifest));
        Ok(())
    }

    #[async_std::test]
    async fn learned_manifest_is_durable_before_dependent_proof_oplog() -> Result<(), HypercoreError>
    {
        let mut source = create_hypercore_with_data(2).await?;
        let proof = source
            .create_proof_with_manifest(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: source.length(),
                }),
                true,
            )
            .await?
            .expect("upgrade proof with manifest");
        let manifest = source.manifest().cloned().expect("source manifest");
        let key = *source.key();

        let storage = Storage::new_memory().await?;
        let mut receiver = Hypercore::new(
            storage,
            HypercoreOptions {
                key: Some(key),
                open: false,
                writable: false,
                ..HypercoreOptions::new()
            },
        )
        .await?;
        assert!(receiver.manifest().is_none());

        // Manifest installation performs the bitfield/tree/header checkpoint first.
        // Let that complete, then fail the proof's oplog write. Reopening the durable
        // state must still see the manifest while the tree remains at its old head.
        receiver.storage.fail_flush_after_for_test(3);
        assert!(receiver.verify_and_apply_proof(&proof).await.is_err());
        assert_eq!(receiver.manifest(), Some(&manifest));
        assert_eq!(receiver.length(), 0);

        let durable = receiver.storage.clone_memory().await?;
        let reopened = Hypercore::new(
            durable,
            HypercoreOptions {
                key: Some(key),
                open: true,
                writable: false,
                ..HypercoreOptions::new()
            },
        )
        .await?;
        assert_eq!(reopened.manifest(), Some(&manifest));
        assert_eq!(reopened.length(), 0);

        assert!(receiver.verify_and_apply_proof(&proof).await?);
        assert_eq!(receiver.length(), source.length());
        Ok(())
    }

    #[async_std::test]
    async fn high_positive_query_values_follow_javascript_noop_semantics()
    -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(1).await?;
        let unsafe_index = crate::encoding::JS_MAX_SAFE_UINT + 1;

        // Hypercore JS accepts positive indexes above Number.MAX_SAFE_INTEGER for
        // has/clear/seek. A missing get still reaches compact-encoding and rejects
        // this value in JS, so get/getRaw retain their safe-integer guard.
        assert!(!hypercore.has(unsafe_index));
        assert!(hypercore.has_range(unsafe_index, unsafe_index)?);
        hypercore.clear(unsafe_index, unsafe_index).await?;
        assert_eq!(hypercore.seek(unsafe_index).await?, None);
        assert!(matches!(
            hypercore.tree_hash(unsafe_index).await,
            Err(HypercoreError::BadArgument { .. })
        ));
        Ok(())
    }

    #[async_std::test]
    async fn key_only_core_promotes_matching_key_pair_to_compat_manifest_on_append()
    -> Result<(), HypercoreError> {
        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        let key = public.to_bytes();
        let storage = Storage::new_memory().await?;
        let mut hypercore = Hypercore::new(
            storage,
            HypercoreOptions {
                key: Some(key),
                ..HypercoreOptions::new()
            },
        )
        .await?;
        assert!(hypercore.manifest().is_none());
        assert!(!hypercore.writable());

        hypercore.set_key_pair(Some(PartialKeypair {
            public,
            secret: Some(signing_key),
        }));
        // JS setKeyPair() intentionally does not refresh the public `writable`
        // property, even though append starts using the new key pair immediately.
        assert!(!hypercore.writable());
        hypercore.append(b"compat").await?;

        assert!(hypercore.compat());
        assert!(hypercore.manifest().is_some());
        assert_eq!(hypercore.get(0).await?, Some(b"compat".to_vec()));

        hypercore.set_key_pair(None);
        assert!(!hypercore.writable());
        Ok(())
    }

    #[async_std::test]
    async fn set_key_pair_keeps_public_writable_snapshot_like_javascript()
    -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(0).await?;
        assert!(hypercore.writable());

        hypercore.set_key_pair(None);
        assert!(hypercore.writable());
        assert!(matches!(
            hypercore.append(b"x").await,
            Err(HypercoreError::NotWritable)
        ));
        Ok(())
    }

    #[async_std::test]
    async fn failed_compat_manifest_promotion_is_not_durable() -> Result<(), HypercoreError> {
        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        let key = public.to_bytes();
        let mut hypercore = Hypercore::new(
            Storage::new_memory().await?,
            HypercoreOptions {
                key: Some(key),
                ..HypercoreOptions::new()
            },
        )
        .await?;
        hypercore.set_key_pair(Some(PartialKeypair {
            public,
            secret: None,
        }));

        let error = hypercore
            .append_batch_with_options(
                [b"x".as_slice()],
                AppendOptions {
                    writable: true,
                    ..AppendOptions::default()
                },
            )
            .await
            .expect_err("public-only key pair cannot sign");
        assert!(matches!(error, HypercoreError::BadArgument { .. }));
        assert!(hypercore.manifest().is_some());
        assert!(hypercore.compat());

        let storage = hypercore.storage.clone_memory().await?;
        drop(hypercore);
        let reopened = Hypercore::new(
            storage,
            HypercoreOptions {
                key: Some(key),
                open: true,
                writable: false,
                ..HypercoreOptions::new()
            },
        )
        .await?;
        assert!(reopened.manifest().is_none());
        assert!(!reopened.compat());
        Ok(())
    }

    #[async_std::test]
    async fn encrypted_key_only_reader_keeps_padding_zero_until_manifest_arrives()
    -> Result<(), HypercoreError> {
        let source = create_hypercore_with_data(0).await?;
        let storage = Storage::new_memory().await?;
        let mut options = HypercoreOptions::new();
        options.key = Some(*source.key());
        options.writable = false;
        options.encryption_key = Some([9u8; 32]);
        let mut reader = Hypercore::new(storage, options).await?;

        assert!(reader.manifest().is_none());
        assert_eq!(reader.padding(), 0);

        reader
            .set_manifest(source.manifest().cloned().expect("source manifest"))
            .await?;
        assert_eq!(reader.padding(), DefaultEncryption::PADDING);
        Ok(())
    }

    #[async_std::test]
    async fn failed_data_cleanup_after_truncate_keeps_live_tree_on_committed_head()
    -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(3).await?;

        // The truncation oplog entry is the first write. Let it commit, then fail the
        // packed data-file truncate. The logical head must already be the new one because
        // crash recovery will replay that persisted oplog entry as committed.
        hypercore.storage.fail_flush_after_for_test(1);
        assert!(hypercore.truncate(1).await.is_err());
        assert_eq!(hypercore.length(), 1);
        assert_eq!(hypercore.contiguous_length(), 1);
        assert_eq!(hypercore.get(1).await?, None);

        hypercore.flush().await?;
        let key = *hypercore.key();
        let storage = hypercore.storage.clone_memory().await?;
        let mut options = HypercoreOptions::new();
        options.key = Some(key);
        options.open = true;
        options.writable = false;
        let mut reopened = Hypercore::new(storage, options).await?;
        assert_eq!(reopened.length(), 1);
        assert_eq!(reopened.get(0).await?, Some(b"#0".to_vec()));
        assert_eq!(reopened.get(1).await?, None);
        Ok(())
    }

    #[async_std::test]
    async fn encrypted_append_validates_padded_size_before_max_length() -> Result<(), HypercoreError>
    {
        let mut hypercore = HypercoreBuilder::new(Storage::new_memory().await?)
            .encryption_key([31u8; 32])
            .build()
            .await?;
        let block = vec![0u8; MAX_SUGGESTED_BLOCK_SIZE];

        let error = hypercore
            .append_batch_with_options(
                [&block],
                AppendOptions {
                    max_length: Some(0),
                    ..AppendOptions::default()
                },
            )
            .await
            .expect_err("Hypercore JS checks the padded encoded block before maxLength");

        assert!(matches!(error, HypercoreError::BadArgument { .. }));
        assert_eq!(hypercore.length(), 0);
        Ok(())
    }

    #[async_std::test]
    async fn append_validates_block_size_before_max_length() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(0).await?;
        let oversized = vec![0u8; MAX_SUGGESTED_BLOCK_SIZE + 1];

        let error = hypercore
            .append_batch_with_options(
                [&oversized],
                AppendOptions {
                    max_length: Some(0),
                    ..AppendOptions::default()
                },
            )
            .await
            .expect_err("Hypercore JS rejects an oversized block before applying maxLength");

        assert!(matches!(error, HypercoreError::BadArgument { .. }));
        assert_eq!(hypercore.length(), 0);
        Ok(())
    }

    #[async_std::test]
    async fn marked_get_rejects_unrepresentable_end_index() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(0).await?;
        hypercore.start_marking().await?;

        let error = hypercore
            .get(u64::MAX)
            .await
            .expect_err("marking index + 1 must not overflow");

        assert!(matches!(error, HypercoreError::BadArgument { .. }));
        Ok(())
    }

    #[async_std::test]
    async fn get_rejects_indexes_above_javascript_safe_integer() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(1).await?;

        assert_eq!(
            hypercore.get(crate::encoding::JS_MAX_SAFE_UINT).await?,
            None
        );
        assert_eq!(
            hypercore.get_raw(crate::encoding::JS_MAX_SAFE_UINT).await?,
            None
        );

        let unsafe_index = crate::encoding::JS_MAX_SAFE_UINT + 1;
        assert!(matches!(
            hypercore.get(unsafe_index).await,
            Err(HypercoreError::BadArgument { .. })
        ));
        assert!(matches!(
            hypercore.get_raw(unsafe_index).await,
            Err(HypercoreError::BadArgument { .. })
        ));
        Ok(())
    }

    #[async_std::test]
    async fn tree_hash_beyond_length_matches_javascript_error_class() -> Result<(), HypercoreError>
    {
        let mut hypercore = create_hypercore_with_data(2).await?;

        let error = hypercore
            .tree_hash(3)
            .await
            .expect_err("Hypercore JS fails when a requested tree root is not present");

        assert!(matches!(error, HypercoreError::InvalidOperation { .. }));
        Ok(())
    }

    #[async_std::test]
    async fn signable_beyond_length_matches_tree_hash_error_class() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(2).await?;

        let error = hypercore
            .signable(3, hypercore.fork())
            .await
            .expect_err("Hypercore JS signable delegates to treeHash for the requested length");

        assert!(matches!(error, HypercoreError::InvalidOperation { .. }));
        Ok(())
    }

    #[async_std::test]
    async fn partial_signature_beyond_length_matches_javascript_upgrade_error()
    -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(2).await?;
        let signature = hypercore.tree.signature.clone().expect("signed test core");

        let error = hypercore
            .partial_signature(0, 1, Some(3), Some(&signature))
            .await
            .expect_err("Hypercore JS rejects an upgrade past the current tree");

        assert!(matches!(error, HypercoreError::InvalidOperation { .. }));
        Ok(())
    }

    #[async_std::test]
    async fn open_repairs_stale_contiguous_hint_from_bitfield() -> Result<(), HypercoreError> {
        let mut core = create_hypercore_with_data(3).await?;
        assert_eq!(core.contiguous_length(), 3);

        core.header.hints.contiguous_length = 0;
        core.flush().await?;
        let storage = std::mem::replace(&mut core.storage, Storage::new_memory().await?);
        drop(core);

        let mut reopened = crate::HypercoreBuilder::new(storage)
            .open(true)
            .build()
            .await?;
        assert_eq!(reopened.contiguous_length(), 3);

        // The repair is persisted during open, not merely fixed in memory.
        let storage = std::mem::replace(&mut reopened.storage, Storage::new_memory().await?);
        drop(reopened);
        let reopened_again = crate::HypercoreBuilder::new(storage)
            .open(true)
            .build()
            .await?;
        assert_eq!(reopened_again.contiguous_length(), 3);
        Ok(())
    }

    #[cfg(feature = "shared-core")]
    #[async_std::test]
    async fn finishing_recovery_clears_and_persists_the_recovery_hint() -> Result<(), HypercoreError>
    {
        let mut core = create_hypercore_with_data(2).await?;
        core.header.hints.recovering = 1;
        core.flush().await?;

        let storage = std::mem::replace(&mut core.storage, Storage::new_memory().await?);
        drop(core);
        let mut reopened = crate::HypercoreBuilder::new(storage)
            .open(true)
            .build()
            .await?;
        assert_eq!(reopened.recovering(), 1);
        reopened.finish_recovery().await?;
        assert_eq!(reopened.recovering(), 0);

        let storage = std::mem::replace(&mut reopened.storage, Storage::new_memory().await?);
        drop(reopened);
        let reopened_again = crate::HypercoreBuilder::new(storage)
            .open(true)
            .build()
            .await?;
        assert_eq!(reopened_again.recovering(), 0);
        Ok(())
    }

    #[cfg(feature = "replication")]
    #[async_std::test]
    async fn remote_contiguous_hint_survives_reopen() -> Result<(), HypercoreError> {
        let mut core = create_hypercore_with_data(4).await?;
        assert!(core.update_remote_contiguous_length(3).await?);
        assert_eq!(core.remote_contiguous_length(), 3);

        let storage = std::mem::replace(&mut core.storage, Storage::new_memory().await?);
        drop(core);
        let reopened = crate::HypercoreBuilder::new(storage)
            .open(true)
            .build()
            .await?;
        assert_eq!(reopened.remote_contiguous_length(), 3);
        Ok(())
    }

    #[cfg(feature = "replication")]
    #[async_std::test]
    async fn failed_remote_contiguous_hint_flush_can_be_retried() -> Result<(), HypercoreError> {
        let mut core = create_hypercore_with_data(4).await?;
        core.storage.fail_flush_after_for_test(0);

        assert!(core.update_remote_contiguous_length(3).await.is_err());
        assert_eq!(core.remote_contiguous_length(), 0);

        assert!(core.update_remote_contiguous_length(3).await?);
        assert_eq!(core.remote_contiguous_length(), 3);
        Ok(())
    }

    #[async_std::test]
    async fn default_truncate_rejects_fork_above_javascript_safe_integer()
    -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(1).await?;
        hypercore
            .truncate_with_options(
                1,
                TruncateOptions {
                    fork: Some(crate::encoding::JS_MAX_SAFE_UINT),
                    ..TruncateOptions::default()
                },
            )
            .await?;
        assert_eq!(hypercore.fork(), crate::encoding::JS_MAX_SAFE_UINT);

        let error = hypercore.truncate(0).await.expect_err(
            "the default fork increment must stay within JavaScript's safe integer range",
        );

        assert!(matches!(error, HypercoreError::InvalidOperation { .. }));
        assert_eq!(hypercore.fork(), crate::encoding::JS_MAX_SAFE_UINT);
        assert_eq!(hypercore.length(), 1);
        Ok(())
    }

    #[async_std::test]
    async fn explicit_truncate_rejects_fork_above_javascript_safe_integer()
    -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(1).await?;
        let original_fork = hypercore.fork();

        let error = hypercore
            .truncate_with_options(
                1,
                TruncateOptions {
                    fork: Some(crate::encoding::JS_MAX_SAFE_UINT + 1),
                    ..TruncateOptions::default()
                },
            )
            .await
            .expect_err("JavaScript compact encoding cannot persist an unsafe fork");

        assert!(matches!(error, HypercoreError::InvalidOperation { .. }));
        assert_eq!(hypercore.fork(), original_fork);
        assert_eq!(hypercore.length(), 1);
        Ok(())
    }

    #[async_std::test]
    async fn signable_rejects_fork_above_javascript_uint64_range() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(1).await?;
        assert!(
            hypercore
                .signable(1, crate::encoding::JS_MAX_SAFE_UINT + 1)
                .await
                .is_err()
        );
        Ok(())
    }

    #[async_std::test]
    async fn remote_tree_proof_rejects_unrepresentable_tree_index_like_js()
    -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(1).await?;
        let error = hypercore
            .generate_remote_proof_for_tree_node(u64::MAX)
            .await
            .expect_err("invalid flat-tree input must be rejected instead of panicking");
        assert!(matches!(error, HypercoreError::InvalidOperation { .. }));
        Ok(())
    }

    #[async_std::test]
    async fn core_create_proof_block_only() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(10).await?;

        let proof = hypercore
            .create_proof(Some(RequestBlock { index: 4, nodes: 2 }), None, None, None)
            .await?
            .unwrap();
        let block = proof.block.unwrap();
        assert_eq!(proof.upgrade, None);
        assert_eq!(proof.seek, None);
        assert_eq!(block.index, 4);
        assert_eq!(block.nodes.len(), 2);
        assert_eq!(block.nodes[0].index, 10);
        assert_eq!(block.nodes[1].index, 13);
        Ok(())
    }

    #[async_std::test]
    async fn core_create_proof_block_and_upgrade() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(10).await?;
        let proof = hypercore
            .create_proof(
                Some(RequestBlock { index: 4, nodes: 0 }),
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: 10,
                }),
            )
            .await?
            .unwrap();
        let block = proof.block.unwrap();
        let upgrade = proof.upgrade.unwrap();
        assert_eq!(proof.seek, None);
        assert_eq!(block.index, 4);
        assert_eq!(block.nodes.len(), 3);
        assert_eq!(block.nodes[0].index, 10);
        assert_eq!(block.nodes[1].index, 13);
        assert_eq!(block.nodes[2].index, 3);
        assert_eq!(upgrade.start, 0);
        assert_eq!(upgrade.length, 10);
        assert_eq!(upgrade.nodes.len(), 1);
        assert_eq!(upgrade.nodes[0].index, 17);
        assert_eq!(upgrade.additional_nodes.len(), 0);
        Ok(())
    }

    #[async_std::test]
    async fn core_create_proof_block_and_upgrade_and_additional() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(10).await?;
        let proof = hypercore
            .create_proof(
                Some(RequestBlock { index: 4, nodes: 0 }),
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: 8,
                }),
            )
            .await?
            .unwrap();
        let block = proof.block.unwrap();
        let upgrade = proof.upgrade.unwrap();
        assert_eq!(proof.seek, None);
        assert_eq!(block.index, 4);
        assert_eq!(block.nodes.len(), 3);
        assert_eq!(block.nodes[0].index, 10);
        assert_eq!(block.nodes[1].index, 13);
        assert_eq!(block.nodes[2].index, 3);
        assert_eq!(upgrade.start, 0);
        assert_eq!(upgrade.length, 8);
        assert_eq!(upgrade.nodes.len(), 0);
        assert_eq!(upgrade.additional_nodes.len(), 1);
        assert_eq!(upgrade.additional_nodes[0].index, 17);
        Ok(())
    }

    #[async_std::test]
    async fn core_create_proof_block_and_upgrade_from_existing_state() -> Result<(), HypercoreError>
    {
        let mut hypercore = create_hypercore_with_data(10).await?;
        let proof = hypercore
            .create_proof(
                Some(RequestBlock { index: 1, nodes: 0 }),
                None,
                None,
                Some(RequestUpgrade {
                    start: 1,
                    length: 9,
                }),
            )
            .await?
            .unwrap();
        let block = proof.block.unwrap();
        let upgrade = proof.upgrade.unwrap();
        assert_eq!(proof.seek, None);
        assert_eq!(block.index, 1);
        assert_eq!(block.nodes.len(), 0);
        assert_eq!(upgrade.start, 1);
        assert_eq!(upgrade.length, 9);
        assert_eq!(upgrade.nodes.len(), 3);
        assert_eq!(upgrade.nodes[0].index, 5);
        assert_eq!(upgrade.nodes[1].index, 11);
        assert_eq!(upgrade.nodes[2].index, 17);
        assert_eq!(upgrade.additional_nodes.len(), 0);
        Ok(())
    }

    #[async_std::test]
    async fn core_create_proof_block_and_upgrade_from_existing_state_with_additional()
    -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(10).await?;
        let proof = hypercore
            .create_proof(
                Some(RequestBlock { index: 1, nodes: 0 }),
                None,
                None,
                Some(RequestUpgrade {
                    start: 1,
                    length: 5,
                }),
            )
            .await?
            .unwrap();
        let block = proof.block.unwrap();
        let upgrade = proof.upgrade.unwrap();
        assert_eq!(proof.seek, None);
        assert_eq!(block.index, 1);
        assert_eq!(block.nodes.len(), 0);
        assert_eq!(upgrade.start, 1);
        assert_eq!(upgrade.length, 5);
        assert_eq!(upgrade.nodes.len(), 2);
        assert_eq!(upgrade.nodes[0].index, 5);
        assert_eq!(upgrade.nodes[1].index, 9);
        assert_eq!(upgrade.additional_nodes.len(), 2);
        assert_eq!(upgrade.additional_nodes[0].index, 13);
        assert_eq!(upgrade.additional_nodes[1].index, 17);
        Ok(())
    }

    #[async_std::test]
    async fn core_create_proof_seek_only_without_upgrade_is_empty() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(10).await?;
        let proof = hypercore
            .create_proof(
                None,
                None,
                Some(RequestSeek {
                    bytes: u64::MAX,
                    padding: u64::MAX,
                }),
                None,
            )
            .await?
            .expect("seek-only proof");
        assert!(proof.block.is_none());
        assert!(proof.hash.is_none());
        assert!(proof.seek.is_none());
        assert!(proof.upgrade.is_none());
        Ok(())
    }

    #[async_std::test]
    async fn core_create_proof_block_and_seek_1_no_upgrade() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(10).await?;
        let proof = hypercore
            .create_proof(
                Some(RequestBlock { index: 4, nodes: 2 }),
                None,
                Some(RequestSeek {
                    bytes: 8,
                    padding: 0,
                }),
                None,
            )
            .await?
            .unwrap();
        let block = proof.block.unwrap();
        assert_eq!(proof.seek, None); // seek included in block
        assert_eq!(proof.upgrade, None);
        assert_eq!(block.index, 4);
        assert_eq!(block.nodes.len(), 2);
        assert_eq!(block.nodes[0].index, 10);
        assert_eq!(block.nodes[1].index, 13);
        Ok(())
    }

    #[async_std::test]
    async fn core_create_proof_block_and_seek_2_no_upgrade() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(10).await?;
        let proof = hypercore
            .create_proof(
                Some(RequestBlock { index: 4, nodes: 2 }),
                None,
                Some(RequestSeek {
                    bytes: 10,
                    padding: 0,
                }),
                None,
            )
            .await?
            .unwrap();
        let block = proof.block.unwrap();
        assert_eq!(proof.seek, None); // seek included in block
        assert_eq!(proof.upgrade, None);
        assert_eq!(block.index, 4);
        assert_eq!(block.nodes.len(), 2);
        assert_eq!(block.nodes[0].index, 10);
        assert_eq!(block.nodes[1].index, 13);
        Ok(())
    }

    #[async_std::test]
    async fn core_create_proof_block_and_seek_3_no_upgrade() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(10).await?;
        let proof = hypercore
            .create_proof(
                Some(RequestBlock { index: 4, nodes: 2 }),
                None,
                Some(RequestSeek {
                    bytes: 13,
                    padding: 0,
                }),
                None,
            )
            .await?
            .unwrap();
        let block = proof.block.unwrap();
        let seek = proof.seek.unwrap();
        assert_eq!(proof.upgrade, None);
        assert_eq!(block.index, 4);
        assert_eq!(block.nodes.len(), 1);
        assert_eq!(block.nodes[0].index, 10);
        assert_eq!(seek.nodes.len(), 2);
        assert_eq!(seek.nodes[0].index, 12);
        assert_eq!(seek.nodes[1].index, 14);
        Ok(())
    }

    #[async_std::test]
    async fn core_create_proof_seek_with_padding_matches_js() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(16).await?;
        let proof = hypercore
            .create_proof(
                Some(RequestBlock { index: 0, nodes: 4 }),
                None,
                Some(RequestSeek {
                    bytes: 7,
                    padding: 1,
                }),
                None,
            )
            .await?
            .unwrap();
        let block = proof.block.unwrap();
        let seek = proof.seek.unwrap();
        assert_eq!(proof.upgrade, None);
        assert_eq!(
            block
                .nodes
                .iter()
                .map(|node| node.index)
                .collect::<Vec<_>>(),
            vec![2, 5, 23]
        );
        assert_eq!(
            seek.nodes.iter().map(|node| node.index).collect::<Vec<_>>(),
            vec![12, 14, 9]
        );
        Ok(())
    }

    #[async_std::test]
    async fn core_create_proof_block_and_seek_to_tree_no_upgrade() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(16).await?;
        let proof = hypercore
            .create_proof(
                Some(RequestBlock { index: 0, nodes: 4 }),
                None,
                Some(RequestSeek {
                    bytes: 26,
                    padding: 0,
                }),
                None,
            )
            .await?
            .unwrap();
        let block = proof.block.unwrap();
        let seek = proof.seek.unwrap();
        assert_eq!(proof.upgrade, None);
        assert_eq!(block.nodes.len(), 3);
        assert_eq!(block.nodes[0].index, 2);
        assert_eq!(block.nodes[1].index, 5);
        assert_eq!(block.nodes[2].index, 11);
        assert_eq!(seek.nodes.len(), 2);
        assert_eq!(seek.nodes[0].index, 19);
        assert_eq!(seek.nodes[1].index, 27);
        Ok(())
    }

    #[async_std::test]
    async fn core_create_proof_block_and_seek_with_upgrade() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(10).await?;
        let proof = hypercore
            .create_proof(
                Some(RequestBlock { index: 4, nodes: 2 }),
                None,
                Some(RequestSeek {
                    bytes: 13,
                    padding: 0,
                }),
                Some(RequestUpgrade {
                    start: 8,
                    length: 2,
                }),
            )
            .await?
            .unwrap();
        let block = proof.block.unwrap();
        let seek = proof.seek.unwrap();
        let upgrade = proof.upgrade.unwrap();
        assert_eq!(block.index, 4);
        assert_eq!(block.nodes.len(), 1);
        assert_eq!(block.nodes[0].index, 10);
        assert_eq!(seek.nodes.len(), 2);
        assert_eq!(seek.nodes[0].index, 12);
        assert_eq!(seek.nodes[1].index, 14);
        assert_eq!(upgrade.nodes.len(), 1);
        assert_eq!(upgrade.nodes[0].index, 17);
        assert_eq!(upgrade.additional_nodes.len(), 0);
        Ok(())
    }

    #[async_std::test]
    async fn core_create_proof_seek_with_upgrade() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(10).await?;
        let proof = hypercore
            .create_proof(
                None,
                None,
                Some(RequestSeek {
                    bytes: 13,
                    padding: 0,
                }),
                Some(RequestUpgrade {
                    start: 0,
                    length: 10,
                }),
            )
            .await?
            .unwrap();
        let seek = proof.seek.unwrap();
        let upgrade = proof.upgrade.unwrap();
        assert_eq!(proof.block, None);
        assert_eq!(seek.nodes.len(), 4);
        assert_eq!(seek.nodes[0].index, 12);
        assert_eq!(seek.nodes[1].index, 14);
        assert_eq!(seek.nodes[2].index, 9);
        assert_eq!(seek.nodes[3].index, 3);
        assert_eq!(upgrade.nodes.len(), 1);
        assert_eq!(upgrade.nodes[0].index, 17);
        assert_eq!(upgrade.additional_nodes.len(), 0);
        Ok(())
    }

    #[async_std::test]
    async fn core_verify_proof_invalid_signature() -> Result<(), HypercoreError> {
        let mut hypercore = create_hypercore_with_data(10).await?;
        // Invalid clone hypercore with a different public key
        let mut hypercore_clone = create_hypercore_with_data(0).await?;
        let proof = hypercore
            .create_proof(
                None,
                Some(RequestBlock { index: 6, nodes: 0 }),
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: 10,
                }),
            )
            .await?
            .unwrap();
        assert!(
            hypercore_clone
                .verify_and_apply_proof(&proof)
                .await
                .is_err()
        );
        Ok(())
    }

    #[async_std::test]
    async fn empty_tree_ignores_proof_request_shape_like_js() -> Result<(), HypercoreError> {
        let mut core = create_hypercore_with_data(0).await?;
        let proof = core
            .create_proof(
                Some(RequestBlock {
                    index: u64::MAX,
                    nodes: u64::MAX,
                }),
                None,
                Some(RequestSeek {
                    bytes: u64::MAX,
                    padding: u64::MAX,
                }),
                Some(RequestUpgrade {
                    start: 0,
                    length: 1,
                }),
            )
            .await?
            .expect("empty-tree proof");
        assert!(proof.block.is_none());
        assert!(proof.hash.is_none());
        assert!(proof.seek.is_none());
        assert!(proof.upgrade.is_none());
        Ok(())
    }

    #[async_std::test]
    async fn proof_requests_reject_indexes_above_javascript_safe_integer()
    -> Result<(), HypercoreError> {
        let mut core = create_hypercore_with_data(2).await?;
        let unsafe_index = crate::encoding::JS_MAX_SAFE_UINT + 1;

        assert!(matches!(
            core.create_proof(
                Some(RequestBlock {
                    index: unsafe_index,
                    nodes: 0
                }),
                None,
                None,
                None
            )
            .await,
            Err(HypercoreError::InvalidOperation { .. })
        ));
        assert!(matches!(
            core.create_proof(
                None,
                Some(RequestBlock {
                    index: unsafe_index,
                    nodes: 0
                }),
                None,
                None
            )
            .await,
            Err(HypercoreError::InvalidOperation { .. })
        ));
        Ok(())
    }

    #[async_std::test]
    async fn direct_seek_proof_rejects_unsafe_node_index_like_javascript()
    -> Result<(), HypercoreError> {
        let mut core = create_hypercore_with_data(1).await?;
        let proof = Proof {
            fork: core.fork(),
            block: None,
            hash: None,
            seek: Some(crate::messages::DataSeek {
                bytes: 0,
                nodes: vec![hypercore_schema::Node::new(
                    crate::encoding::JS_MAX_SAFE_UINT + 1,
                    vec![0; 32],
                    1,
                )],
            }),
            upgrade: None,
            manifest: None,
        };

        assert!(matches!(
            core.verify_and_apply_proof(&proof).await,
            Err(HypercoreError::InvalidOperation { .. })
        ));
        Ok(())
    }

    #[async_std::test]
    async fn public_block_proof_preserves_missing_value_like_javascript()
    -> Result<(), HypercoreError> {
        let mut core = create_hypercore_with_data(2).await?;

        let proof = core
            .create_proof(Some(RequestBlock { index: 3, nodes: 0 }), None, None, None)
            .await?
            .expect("Hypercore JS returns a proof object for an unavailable block");

        let block = proof.block.expect("block proof shape is preserved");
        assert_eq!(block.index, 3);
        assert!(block.value.is_none());
        assert!(block.nodes.is_empty());
        Ok(())
    }

    #[async_std::test]
    async fn empty_proof_request_returns_wire_data_shape() -> Result<(), HypercoreError> {
        let mut core = create_hypercore_with_data(0).await?;

        let proof = core
            .create_proof_with_manifest(None, None, None, None, false)
            .await?
            .expect("empty Hypercore proof");
        assert_eq!(proof.fork, core.fork());
        assert!(proof.block.is_none());
        assert!(proof.hash.is_none());
        assert!(proof.seek.is_none());
        assert!(proof.upgrade.is_none());
        assert!(proof.manifest.is_none());

        let proof = core
            .create_proof_with_manifest(None, None, None, None, true)
            .await?
            .expect("manifest-only Hypercore proof");
        assert_eq!(proof.manifest, core.manifest().cloned());
        Ok(())
    }

    #[async_std::test]
    async fn missing_nodes_returns_zero_for_huge_out_of_tree_indexes_like_js()
    -> Result<(), HypercoreError> {
        let mut core = create_hypercore_with_data(1).await?;

        assert_eq!(core.missing_nodes(1).await?, 0);
        assert_eq!(
            core.missing_nodes(crate::encoding::JS_MAX_SAFE_UINT + 1)
                .await?,
            0
        );
        assert_eq!(core.missing_nodes(1u64 << 60).await?, 0);
        assert_eq!(core.missing_nodes(u64::MAX).await?, 0);
        assert_eq!(
            core.missing_nodes_from_merkle_tree_index(u64::MAX).await?,
            0
        );
        Ok(())
    }

    #[async_std::test]
    async fn core_verify_and_apply_proof() -> Result<(), HypercoreError> {
        let mut main = create_hypercore_with_data(10).await?;
        let mut clone = create_hypercore_with_data_and_key_pair(
            0,
            PartialKeypair {
                public: main.key_pair().expect("writer keypair").public,
                secret: None,
            },
        )
        .await?;
        let index = 6;
        let nodes = clone.missing_nodes(index).await?;
        let proof = main
            .create_proof(
                None,
                Some(RequestBlock { index, nodes }),
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: 10,
                }),
            )
            .await?
            .unwrap();
        assert!(clone.verify_and_apply_proof(&proof).await?);
        let main_info = main.info();
        let clone_info = clone.info();
        assert_eq!(main_info.byte_length, clone_info.byte_length);
        assert_eq!(main_info.length, clone_info.length);
        assert!(main.get(6).await?.is_some());
        assert!(clone.get(6).await?.is_none());

        // Fetch data for index 6 and verify it is found
        let index = 6;
        let nodes = clone.missing_nodes(index).await?;
        let proof = main
            .create_proof(Some(RequestBlock { index, nodes }), None, None, None)
            .await?
            .unwrap();
        assert!(clone.verify_and_apply_proof(&proof).await?);
        Ok(())
    }

    #[async_std::test]
    async fn shorter_upgrade_rejects_before_signature_verification_like_js()
    -> Result<(), HypercoreError> {
        let signing_key = generate_signing_key();
        let key_pair = PartialKeypair {
            public: signing_key.verifying_key(),
            secret: Some(signing_key),
        };
        let mut remote = create_hypercore_with_data_and_key_pair(1, key_pair.clone()).await?;
        let mut local = create_hypercore_with_data_and_key_pair(2, key_pair).await?;

        let mut proof = remote
            .create_proof(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: 1,
                }),
            )
            .await?
            .expect("upgrade proof");
        let signature = proof
            .upgrade
            .as_mut()
            .and_then(|upgrade| upgrade.signature.as_mut())
            .expect("signed upgrade");
        signature[0] ^= 0x80;

        // Hypercore JS 11.35.4 rejects this shape in MerkleTree.verify before it
        // reaches downgrade/signature verification: `Expected node 5, got node 0`.
        let error = local
            .verify_and_apply_proof(&proof)
            .await
            .expect_err("shorter upgrade should reject");
        assert!(
            matches!(error, HypercoreError::InvalidOperation { ref context } if context == "Expected node 5, got node 0")
        );
        assert_eq!(local.length(), 2);
        Ok(())
    }

    #[cfg(feature = "replication")]
    #[async_std::test]
    async fn reorg_finds_common_ancestor_and_keeps_remote_suffix_sparse()
    -> Result<(), HypercoreError> {
        let signing_key = generate_signing_key();
        let key_pair = PartialKeypair {
            public: signing_key.verifying_key(),
            secret: Some(signing_key),
        };
        let mut local = create_hypercore_with_data_and_key_pair(5, key_pair.clone()).await?;
        let mut remote = create_hypercore_with_data_and_key_pair(5, key_pair).await?;
        remote.truncate(4).await?;
        remote.append(b"different").await?;
        assert_eq!(local.fork(), 0);
        assert_eq!(remote.fork(), 1);

        let initial = remote
            .create_proof_with_manifest(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: remote.length(),
                }),
                true,
            )
            .await?
            .expect("fork proof");
        let mut reorg = local.verify_reorg(&initial).await?;

        while let Some(want) = reorg.want {
            let proof = remote
                .create_proof(
                    None,
                    Some(RequestBlock {
                        index: 2 * want.start,
                        nodes: want.nodes,
                    }),
                    None,
                    None,
                )
                .await?
                .expect("reorg hash proof");
            assert!(local.update_reorg(&mut reorg, &proof).await?);
        }

        assert_eq!(reorg.changeset.ancestors, 4);
        assert!(local.apply_reorg(reorg).await?);
        assert_eq!(local.fork(), 1);
        assert_eq!(local.length(), 5);
        assert_eq!(local.get(3).await?.as_deref(), Some(b"#3".as_slice()));
        assert!(local.get(4).await?.is_none());
        Ok(())
    }

    #[cfg(feature = "replication")]
    #[async_std::test]
    async fn reorg_is_journaled_before_divergent_data_is_destroyed() -> Result<(), HypercoreError> {
        let signing_key = generate_signing_key();
        let key_pair = PartialKeypair {
            public: signing_key.verifying_key(),
            secret: Some(signing_key),
        };
        let mut local = create_hypercore_with_data_and_key_pair(5, key_pair.clone()).await?;
        let mut remote = create_hypercore_with_data_and_key_pair(5, key_pair).await?;
        remote.truncate(4).await?;
        remote.append(b"different").await?;

        let initial = remote
            .create_proof_with_manifest(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: remote.length(),
                }),
                true,
            )
            .await?
            .expect("fork proof");
        let mut reorg = local.verify_reorg(&initial).await?;
        while let Some(want) = reorg.want {
            let proof = remote
                .create_proof(
                    None,
                    Some(RequestBlock {
                        index: 2 * want.start,
                        nodes: want.nodes,
                    }),
                    None,
                    None,
                )
                .await?
                .expect("reorg hash proof");
            assert!(local.update_reorg(&mut reorg, &proof).await?);
        }

        // Let the reorg oplog write succeed, then fail the packed-data cleanup. Once
        // the journal write is durable the live tree must already expose the new fork;
        // otherwise a returned I/O error would leave the old head pointing at bytes that
        // had already been destroyed by the cleanup.
        local.storage.fail_flush_after_for_test(1);
        assert!(local.apply_reorg(reorg).await.is_err());
        assert_eq!(local.fork(), 1);
        assert_eq!(local.length(), 5);
        assert_eq!(local.get(3).await?.as_deref(), Some(b"#3".as_slice()));
        assert!(local.get(4).await?.is_none());

        local.flush().await?;
        Ok(())
    }

    #[async_std::test]
    async fn proof_upgrade_inside_prologue_expands_to_full_prologue() -> Result<(), HypercoreError>
    {
        let mut source = create_hypercore_with_data(8).await?;
        let prologue_hash = source.tree_hash(8).await?;
        let mut manifest = source.manifest.clone().expect("source manifest");
        manifest.prologue = Some(crate::crypto::ManifestPrologue {
            hash: prologue_hash,
            length: 8,
        });
        source.manifest = Some(manifest);

        let proof = source
            .create_proof(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 3,
                    length: 1,
                }),
            )
            .await?
            .expect("normalized prologue proof");
        let upgrade = proof.upgrade.expect("upgrade proof");
        assert_eq!(upgrade.start, 0);
        assert_eq!(upgrade.length, 8);
        Ok(())
    }

    #[async_std::test]
    async fn fully_remote_prologue_authenticates_without_signature() -> Result<(), HypercoreError> {
        let mut source = create_hypercore_with_data(8).await?;
        let prologue_hash = source.tree_hash(8).await?;
        let manifest = Manifest {
            version: 1,
            allow_patch: false,
            quorum: 0,
            signers: vec![],
            prologue: Some(crate::crypto::ManifestPrologue {
                hash: prologue_hash,
                length: 8,
            }),
            linked: None,
            user_data: None,
        };
        let storage = Storage::new_memory().await?;
        let verifier_core = Hypercore::new(
            storage,
            HypercoreOptions {
                manifest: Some(manifest),
                compat: Some(false),
                ..HypercoreOptions::new()
            },
        )
        .await?;

        let mut proof = source
            .create_proof(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: 8,
                }),
            )
            .await?
            .expect("upgrade proof");
        proof.manifest = None;
        proof.upgrade.as_mut().expect("upgrade").signature = None;

        let verified = verifier_core.verify_fully_remote(&proof)?;
        assert_eq!(verified.length, 8);
        assert!(verified.signature.is_none());
        Ok(())
    }

    #[async_std::test]
    async fn fully_remote_proof_verifies_and_recovers_tree_nodes() -> Result<(), HypercoreError> {
        let mut source = create_hypercore_with_data(8).await?;
        let remote = source.generate_remote_proof_for_tree_node(3).await?;
        let (wire, rest) = WireData::decode(&remote[32..])?;
        assert!(rest.is_empty());
        let verified = source.verify_fully_remote(&wire.clone().into_proof())?;
        assert!(verified.upgraded);
        assert!(verified.length > 0);

        let storage = Storage::new_memory().await?;
        let mut repair = Hypercore::new(
            storage,
            HypercoreOptions {
                key: Some(source.key),
                manifest: source.manifest.clone(),
                compat: Some(source.compat),
                open: false,
                wait: true,
                timeout_ms: 0,
                active: Some(true),
                ..HypercoreOptions::new()
            },
        )
        .await?;

        // JS writes only the proof's upgrade nodes through its recovery storage
        // batch. An unrelated pending Merkle node must survive both a failed
        // repair write and the successful retry.
        const UNRELATED_INDEX: u64 = 10_000;
        repair.tree.add_node(hypercore_schema::Node::new(
            UNRELATED_INDEX,
            vec![0xabu8; 32],
            1,
        ));
        repair.storage.fail_flush_after_for_test(0);
        assert!(repair.recover_from_remote_proof(&remote).await.is_err());
        #[cfg(feature = "shared-core")]
        assert!(!repair.storage.transaction_active());

        assert!(repair.recover_from_remote_proof(&remote).await?);
        let pending = repair.tree.flush_nodes()?;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].index, UNRELATED_INDEX * 40);
        Ok(())
    }

    #[async_std::test]
    async fn fully_remote_repair_ignores_trailing_extension_bytes_like_js()
    -> Result<(), HypercoreError> {
        let mut source = create_hypercore_with_data(8).await?;
        let mut remote = source.generate_remote_proof_for_tree_node(3).await?;
        remote.extend_from_slice(&[0xff, 1, 2, 3]);

        let storage = Storage::new_memory().await?;
        let mut repair = Hypercore::new(
            storage,
            HypercoreOptions {
                key: Some(source.key),
                manifest: source.manifest.clone(),
                compat: Some(source.compat),
                open: false,
                wait: true,
                timeout_ms: 0,
                active: Some(true),
                ..HypercoreOptions::new()
            },
        )
        .await?;

        assert!(repair.recover_from_remote_proof(&remote).await?);
        Ok(())
    }

    #[cfg(feature = "replication")]
    #[async_std::test]
    async fn conflict_freezes_before_header_barrier_and_retries_after_storage_failure()
    -> Result<(), HypercoreError> {
        let signing_key = generate_signing_key();
        let key_pair = PartialKeypair {
            public: signing_key.verifying_key(),
            secret: Some(signing_key),
        };
        let mut local = create_hypercore_with_data_and_key_pair(0, key_pair.clone()).await?;
        let mut remote = create_hypercore_with_data_and_key_pair(0, key_pair).await?;
        local.append(b"local").await?;
        remote.append(b"remote").await?;
        let proof = remote
            .create_proof_with_manifest(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: 1,
                }),
                true,
            )
            .await?
            .expect("conflict proof");

        local.storage.fail_flush_after_for_test(0);
        assert!(local.check_conflict(&proof).await.is_err());
        // Pinned JS sets header.frozen before awaiting tx.flush and does not
        // roll it back when that durability barrier fails.
        assert!(local.frozen());

        // The injected failure is one-shot. A retry must rotate the same
        // logical header checkpoint successfully and only then report conflict.
        assert_eq!(local.check_conflict(&proof).await?, ConflictCheck::Conflict);
        assert!(local.frozen());
        Ok(())
    }

    #[cfg(all(feature = "replication", feature = "shared-core"))]
    #[async_std::test]
    async fn conflict_repair_is_two_phase_atomic_and_retriable_after_storage_failure()
    -> Result<(), HypercoreError> {
        let signing_key = generate_signing_key();
        let key_pair = PartialKeypair {
            public: signing_key.verifying_key(),
            secret: Some(signing_key),
        };
        let mut remote = create_hypercore_with_data_and_key_pair(30, key_pair.clone()).await?;
        let mut local = create_hypercore_with_data_and_key_pair(30, key_pair).await?;

        let proof = remote
            .create_proof_with_manifest(
                None,
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: remote.length(),
                }),
                true,
            )
            .await?
            .expect("full-tree repair proof");

        // Model the repair-mode open state: the authenticated head is retained,
        // while the persisted roots needed to reproduce that head are absent.
        let roots = local.tree.roots.clone();
        let deletes = roots
            .iter()
            .map(|node| local.tree.clear_node(node.index, None))
            .collect::<Result<Vec<_>, _>>()?;
        local.storage.flush_infos(&deletes).await?;
        local.tree.roots.clear();
        local.repair_mode = true;

        // Conflict authentication must stop before mutation so the SharedCore
        // facade can publish `repairing` at the same point as JS.
        assert_eq!(
            local.check_conflict(&proof).await?,
            ConflictCheck::RepairNeeded
        );

        // Repair persistence must not consume unrelated pending Merkle writes.
        // Normal append batching can already leave deferred tree nodes, so keep
        // the complete baseline rather than assuming the pending set is empty.
        let mut pending_before_repair = local
            .tree
            .clone()
            .flush_nodes()?
            .into_iter()
            .map(|info| info.index / 40)
            .collect::<Vec<_>>();
        const UNRELATED_INDEX: u64 = 10_000;
        local.tree.add_node(hypercore_schema::Node::new(
            UNRELATED_INDEX,
            vec![0xabu8; 32],
            1,
        ));

        local.storage.fail_flush_after_for_test(0);
        assert!(local.repair_local_conflict_prefix(&proof).await.is_err());
        assert!(!local.storage.transaction_active());

        // A failed persistence attempt must restore the complete in-memory
        // Merkle overlay; otherwise this would authenticate as already repaired.
        assert_eq!(
            local.check_conflict(&proof).await?,
            ConflictCheck::RepairNeeded
        );

        assert!(local.repair_local_conflict_prefix(&proof).await?);
        assert_eq!(
            local.check_conflict(&proof).await?,
            ConflictCheck::NoConflict
        );
        assert!(local.repair_mode());
        let pending = local.tree.flush_nodes()?;
        let mut pending_after_repair = pending
            .iter()
            .map(|info| info.index / 40)
            .collect::<Vec<_>>();
        pending_before_repair.push(UNRELATED_INDEX);
        pending_before_repair.sort_unstable();
        pending_after_repair.sort_unstable();
        assert_eq!(pending_after_repair, pending_before_repair);
        Ok(())
    }

    #[async_std::test]
    async fn explicit_readonly_blocks_append_overrides_but_allows_zero_same_fork_truncate()
    -> Result<(), HypercoreError> {
        let storage = Storage::new_memory().await?;
        let mut options = HypercoreOptions::new();
        options.writable = false;
        let mut core = Hypercore::new(storage, options).await?;
        assert!(core.readonly());
        assert!(!core.writable());

        assert!(matches!(
            core.append(b"x").await,
            Err(HypercoreError::NotWritable)
        ));
        assert!(matches!(
            core.append_batch_with_options(
                &[b"x".as_slice()],
                AppendOptions {
                    writable: true,
                    ..AppendOptions::default()
                }
            )
            .await,
            Err(HypercoreError::NotWritable)
        ));

        let fork = core.fork();
        core.truncate_with_options(
            0,
            TruncateOptions {
                fork: Some(fork),
                ..TruncateOptions::default()
            },
        )
        .await?;
        assert_eq!(core.fork(), fork);
        Ok(())
    }

    #[cfg(feature = "replication")]
    #[async_std::test]
    async fn availability_bitfields_match_js_segment_growth() -> Result<(), HypercoreError> {
        let storage = Storage::new_memory().await?;
        let mut core = Hypercore::new(storage, HypercoreOptions::new()).await?;

        // A fresh JS bitfield always has segment 0 with 1,024 words.
        let initial = core.availability_bitfields(0, 2_097_152)?;
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].bitfield.len(), 1_024);

        // Crossing page 1 grows segment 0 by x4, not merely to two pages.
        core.bitfield.set(32_768, true)?;
        let grown = core.availability_bitfields(0, 2_097_152)?;
        assert_eq!(grown[0].bitfield.len(), 4_096);

        // A non-zero segment, once present, is allocated at full segment size.
        core.bitfield.set(2_097_152, true)?;
        let second = core.availability_bitfields(2_097_152, 32)?;
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].bitfield.len(), 1);
        assert_eq!(second[0].bitfield[0], 1);
        Ok(())
    }

    pub(crate) async fn create_hypercore_with_data(
        length: u64,
    ) -> Result<Hypercore, HypercoreError> {
        let signing_key = generate_signing_key();
        create_hypercore_with_data_and_key_pair(
            length,
            PartialKeypair {
                public: signing_key.verifying_key(),
                secret: Some(signing_key),
            },
        )
        .await
    }

    pub(crate) async fn create_hypercore_with_data_and_key_pair(
        length: u64,
        key_pair: PartialKeypair,
    ) -> Result<Hypercore, HypercoreError> {
        let storage = Storage::new_memory().await?;
        let mut hypercore = Hypercore::new(
            storage,
            HypercoreOptions {
                key_pair: Some(key_pair),
                open: false,
                wait: true,
                timeout_ms: 0,
                active: Some(true),
                ..HypercoreOptions::new()
            },
        )
        .await?;
        for i in 0..length {
            hypercore.append(format!("#{}", i).as_bytes()).await?;
        }
        Ok(hypercore)
    }
}
