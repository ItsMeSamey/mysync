//! Hypercore's main abstraction. Exposes an append-only, secure log structure.
use compact_encoding::CompactEncoding;
use futures::future::Either;
use std::fmt::Debug;
#[cfg(feature = "shared-core")]
use std::sync::{Arc, Mutex as StdMutex, Weak, atomic::{AtomicU64, Ordering}};
use tracing::instrument;

#[cfg(feature = "cache")]
use crate::common::cache::CacheOptions;
use crate::{
    bitfield::Bitfield,
    common::{BitfieldUpdate, HypercoreError, NodeByteRange, StoreInfo, ValuelessProof},
    crypto::{DefaultEncryption, Manifest, MultiSignature, PartialKeypair, PartialSignature, Verifier, generate_signing_key},
    data::BlockStore,
    oplog::{Header, MAX_OPLOG_ENTRIES_BYTE_SIZE, Oplog},
    storage::Storage,
    tree::{MerkleTree, MerkleTreeChangeset},
};

#[cfg(feature = "replication")]
use crate::{common::StoreInfoInstruction, tree::ReorgBatch};

use crate::messages::{Proof, RequestBlock, RequestSeek, RequestUpgrade, WireData};

/// Hypercore JS warns/rejects individual blocks above this size by default.
pub const MAX_SUGGESTED_BLOCK_SIZE: usize = 15 * 1024 * 1024;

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
    pub(crate) wait: bool,
    pub(crate) timeout_ms: u64,
    pub(crate) active: bool,
    pub(crate) group: Option<[u8; 32]>,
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
            wait: true,
            timeout_ms: 0,
            active: true,
            group: None,
            #[cfg(feature = "cache")]
            node_cache_options: None,
        }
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
    encryption: Option<DefaultEncryption>,
    pub(crate) storage: Storage,
    pub(crate) oplog: Oplog,
    pub(crate) tree: MerkleTree,
    pub(crate) block_store: BlockStore,
    pub(crate) bitfield: Bitfield,
    marks: Bitfield,
    marking: bool,
    repair_mode: bool,
    closed: bool,
    active: bool,
    wait: bool,
    timeout_ms: u64,
    group: Option<[u8; 32]>,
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
    /// Byte length of the hypercore
    pub byte_length: u64,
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

impl Hypercore {
    /// Creates/opens new hypercore using given storage and options
    pub(crate) async fn new(
        mut storage: Storage,
        mut options: HypercoreOptions,
    ) -> Result<Hypercore, HypercoreError> {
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
        storage.flush_infos(&oplog_open_outcome.infos_to_flush).await?;

        if let Some(expected_key) = options.key
            && expected_key != oplog_open_outcome.header.key
        {
            return Err(HypercoreError::InvalidChecksum {
                context: "Stored Hypercore key does not match requested key".into(),
            });
        }
        if let Some(expected_manifest) = options.manifest.as_ref() {
            match oplog_open_outcome.header.manifest.as_ref() {
                Some(stored) if stored != expected_manifest => {
                    return Err(HypercoreError::InvalidChecksum {
                        context: "Stored Hypercore manifest does not match requested manifest".into(),
                    });
                }
                None => {
                    let hash_matches = crate::crypto::manifest_hash(expected_manifest)?
                        == oplog_open_outcome.header.key;
                    let compat_matches = expected_manifest.is_compat(&oplog_open_outcome.header.key);
                    if !hash_matches && !compat_matches {
                        return Err(HypercoreError::InvalidChecksum {
                            context: "Manifest does not authenticate the stored Hypercore key".into(),
                        });
                    }
                    oplog_open_outcome.header.manifest = Some(expected_manifest.clone());
                }
                _ => {}
            }
        }

        let compat = oplog_open_outcome
            .header
            .manifest
            .as_ref()
            .map_or(creation_compat, |manifest| manifest.is_compat(&oplog_open_outcome.header.key));
        let verifier_manifest = oplog_open_outcome.header.manifest.clone().or_else(|| {
            compat.then(|| crate::crypto::default_signer_manifest(oplog_open_outcome.header.key))
        });
        let verifier = verifier_manifest
            .map(|manifest| Verifier::new(manifest, oplog_open_outcome.header.key, compat, options.legacy))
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
        let mut bitfield = match Bitfield::open(None) {
            Either::Right(value) => value,
            Either::Left(instruction) => {
                let info = storage.read_info(instruction).await?;
                match Bitfield::open(Some(info)) {
                    Either::Right(value) => value,
                    Either::Left(instruction) => {
                        let info = storage.read_info(instruction).await?;
                        match Bitfield::open(Some(info)) {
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
        };

        // Hypercore JS sizes the in-memory availability segments from the authenticated
        // tree length even when the backing bitfield contains no downloaded pages.
        bitfield.ensure_length(tree.length);

        // Open persisted mark-and-sweep pages. Marks are deliberately separate from block
        // availability so GC never perturbs replication state while it is tracing live blocks.
        let marks = match Bitfield::open_for(crate::Store::Mark, None) {
            Either::Right(value) => value,
            Either::Left(instruction) => {
                let info = storage.read_info(instruction).await?;
                match Bitfield::open_for(crate::Store::Mark, Some(info)) {
                    Either::Right(value) => value,
                    Either::Left(instruction) => {
                        let info = storage.read_info(instruction).await?;
                        match Bitfield::open_for(crate::Store::Mark, Some(info)) {
                            Either::Right(value) => value,
                            Either::Left(_) => return Err(HypercoreError::InvalidOperation {
                                context: "Could not open mark bitfield".into(),
                            }),
                        }
                    }
                }
            }
        };

        // Process entries stored only to the oplog and not yet flushed into bitfield or tree
        if let Some(entries) = oplog_open_outcome.entries {
            for entry in entries.iter() {
                if let Some(user_data) = &entry.user_data {
                    oplog_open_outcome.header.set_user_data(
                        user_data.key.clone(),
                        Some(user_data.value.clone()),
                    );
                }
                for node in &entry.tree_nodes {
                    tree.add_node(node.clone());
                }

                if let Some(bitfield_update) = &entry.bitfield {
                    bitfield.update(bitfield_update);
                    update_contiguous_length(
                        &mut oplog_open_outcome.header,
                        &bitfield,
                        bitfield_update,
                    );
                }
                if let Some(tree_upgrade) = &entry.tree_upgrade {
                    let mut truncate_infos = Vec::new();
                    let mut changeset = loop {
                        let infos = (!truncate_infos.is_empty()).then_some(truncate_infos.as_slice());
                        match tree.truncate(tree_upgrade.length, tree_upgrade.fork, infos)? {
                            Either::Right(value) => break value,
                            Either::Left(instructions) => {
                                truncate_infos.extend(storage.read_infos_to_vec(&instructions).await?);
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
                        let verifier = verifier.as_ref().ok_or_else(|| HypercoreError::InvalidSignature {
                            context: "Cannot verify stored tree upgrade before a manifest is known".into(),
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

        let stored_group = storage.read_group().await?;
        let group = match (stored_group, options.group) {
            (Some(stored), Some(requested)) if stored != requested => {
                return Err(HypercoreError::InvalidOperation {
                    context: format!("Core is already registered to group: {}", stored.iter().map(|b| format!("{b:02x}")).collect::<String>()),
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
        let oplog = oplog_open_outcome.oplog;
        let header = oplog_open_outcome.header;
        let key = header.key;
        let manifest = header.manifest.clone();
        let key_pair = provided_key_pair.or_else(|| header.key_pair.clone());
        let readonly = !options.writable;
        let writable = !readonly
            && key_pair.as_ref().and_then(|key_pair| key_pair.secret.as_ref()).is_some();

        Ok(Hypercore {
            key,
            manifest,
            key_pair,
            group,
            verifier,
            writable,
            readonly,
            compat,
            legacy: options.legacy,
            encryption: options.encryption_key.map(|encryption_key| DefaultEncryption::new(
                encryption_key,
                &key,
                options.encryption_is_block_key,
                compat,
            )),
            storage,
            oplog,
            tree,
            block_store,
            bitfield,
            marks,
            marking: false,
            repair_mode,
            closed: false,
            active: options.active,
            wait: options.wait,
            timeout_ms: options.timeout_ms,
            header,
            skip_flush_count: 0,
            #[cfg(feature = "replication")]
            events: crate::replication::events::Events::new(),
            #[cfg(feature = "shared-core")]
            snapshot_reorg_limits: StdMutex::new(Vec::new()),
        })
    }

    #[cfg(feature = "shared-core")]
    pub(crate) fn register_snapshot_reorg_limit(&self, limit: &Arc<AtomicU64>) {
        self.snapshot_reorg_limits
            .lock()
            .expect("snapshot reorg registry poisoned")
            .push(Arc::downgrade(limit));
    }

    #[cfg(feature = "shared-core")]
    fn lower_snapshot_reorg_limits(&self, length: u64) {
        let mut limits = self
            .snapshot_reorg_limits
            .lock()
            .expect("snapshot reorg registry poisoned");
        limits.retain(|limit| {
            let Some(limit) = limit.upgrade() else { return false; };
            limit.fetch_min(length, Ordering::AcqRel);
            true
        });
    }

    /// Wait until the core is ready. `HypercoreBuilder::build` opens eagerly, so this only
    /// validates that the core has not been closed.
    pub async fn ready(&self) -> Result<(), HypercoreError> {
        self.ensure_open()
    }

    /// Whether this core has been closed.
    pub const fn closed(&self) -> bool { self.closed }

    /// Whether replication activity is enabled for this core.
    pub const fn active(&self) -> bool { self.active }

    /// Enable or disable replication activity.
    pub fn set_active(&mut self, active: bool) {
        if !self.closed { self.active = active; }
    }

    /// Persistent local group key associated with this core.
    pub const fn group(&self) -> Option<[u8; 32]> { self.group }

    /// Register this core with a group. A core cannot be moved to a different group later.
    pub async fn set_group(&mut self, group: [u8; 32]) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        match self.group {
            Some(current) if current != group => Err(HypercoreError::InvalidOperation {
                context: format!("Core is already registered to group: {}", current.iter().map(|b| format!("{b:02x}")).collect::<String>()),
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
    pub const fn wait(&self) -> bool { self.wait }

    /// Set the default missing-data wait policy.
    pub fn set_wait(&mut self, wait: bool) { self.wait = wait; }

    /// Default request timeout in milliseconds. Zero disables the timeout.
    pub const fn timeout(&self) -> u64 { self.timeout_ms }

    /// Set the default request timeout in milliseconds. Zero disables the timeout.
    pub fn set_timeout(&mut self, timeout_ms: u64) { self.timeout_ms = timeout_ms; }

    /// Flush pending state and close this core. Calling close more than once is harmless.
    pub async fn close(&mut self) -> Result<(), HypercoreError> {
        if self.closed { return Ok(()); }
        self.flush().await?;
        self.active = false;
        self.closed = true;
        Ok(())
    }

    /// Compact persisted storage without changing authenticated or locally available data.
    pub async fn compact(&mut self) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        self.flush().await?;
        self.storage.compact().await
    }

    /// Remove every persisted byte belonging to this core and close it.
    pub async fn purge(&mut self) -> Result<(), HypercoreError> {
        if !self.closed { self.flush().await?; }
        self.storage.purge().await?;
        self.active = false;
        self.closed = true;
        Ok(())
    }

    fn ensure_open(&self) -> Result<(), HypercoreError> {
        if self.closed {
            Err(HypercoreError::SessionClosed { context: "Hypercore is closed".into() })
        } else {
            Ok(())
        }
    }

    /// Create an isolated read-only snapshot at the current authenticated state.
    ///
    /// The snapshot owns an independent storage image, so later truncation or append on
    /// the source cannot invalidate locally available snapshot blocks.
    pub async fn snapshot(&mut self) -> Result<Self, HypercoreError> {
        self.ensure_open()?;
        self.flush().await?;
        let storage = self.storage.clone_memory().await?;
        let mut options = HypercoreOptions::new();
        options.key = Some(self.key);
        options.open = true;
        options.writable = false;
        options.wait = self.wait;
        options.timeout_ms = self.timeout_ms;
        options.active = self.active;
        options.group = self.group;
        if let Some(encryption) = self.encryption.as_ref() {
            let (key, block) = encryption.configuration();
            options.encryption_key = Some(key);
            options.encryption_is_block_key = block;
        }
        let mut snapshot = Self::new(storage, options).await?;
        if snapshot.key_pair.as_ref().and_then(|pair| pair.secret.as_ref()).is_some() {
            snapshot.make_read_only().await?;
            snapshot.readonly = true;
        }
        Ok(snapshot)
    }

    #[cfg(feature = "shared-core")]
    pub(crate) async fn branch_copy(
        &mut self,
        #[cfg(not(target_arch = "wasm32"))] disk_dir: Option<&std::path::PathBuf>,
        #[cfg(target_arch = "wasm32")] _disk_dir: Option<&std::path::PathBuf>,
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

        let mut options = HypercoreOptions::new();
        options.key = Some(self.key);
        options.open = true;
        options.writable = true;
        options.wait = self.wait;
        options.timeout_ms = self.timeout_ms;
        options.active = self.active;
        options.group = self.group;
        if let Some(encryption) = self.encryption.as_ref() {
            let (key, block) = encryption.configuration();
            options.encryption_key = Some(key);
            options.encryption_is_block_key = block;
        }
        Self::new(storage, options).await
    }

    #[cfg(feature = "shared-core")]
    pub(crate) fn encryption_configuration(&self) -> Option<([u8; 32], bool)> {
        self.encryption.as_ref().map(DefaultEncryption::configuration)
    }

    #[cfg(all(feature = "shared-core", not(target_arch = "wasm32")))]
    pub(crate) fn named_session_dir(&self, name: &str) -> Option<std::path::PathBuf> {
        let root = self.storage.disk_dir()?;
        let encoded: String = name.as_bytes().iter().map(|byte| format!("{byte:02x}")).collect();
        Some(root.join("sessions").join(encoded))
    }

    #[cfg(feature = "shared-core")]
    pub(crate) async fn truncate_branch(&mut self, length: u64) -> Result<AppendOutcome, HypercoreError> {
        self.ensure_open()?;
        if length > self.tree.length {
            return Err(HypercoreError::InvalidOperation {
                context: format!("Not a truncation, {length} must be less or equal to {}", self.tree.length),
            });
        }
        if self.manifest.as_ref().and_then(|manifest| manifest.prologue.as_ref()).is_some_and(|p| length < p.length) {
            return Err(HypercoreError::InvalidOperation { context: "Truncation breaks manifest prologue".into() });
        }
        if length == self.tree.length {
            return Ok(AppendOutcome { length: self.tree.length, byte_length: self.tree.byte_length });
        }
        let old_length = self.tree.length;
        let mut changeset = self.changeset_at(length, self.tree.fork).await?;
        changeset.upgraded = true;
        changeset.hash = Some(changeset.hash());
        changeset.signature = None;
        let drop = BitfieldUpdate { drop: true, start: length, length: old_length - length };
        let outcome = self.oplog.append_changeset(&changeset, Some(drop.clone()), false, &self.header)?;
        self.storage.flush_infos(&outcome.infos_to_flush).await?;
        self.header = outcome.header;
        self.bitfield.update(&drop);
        self.header.hints.contiguous_length = self.header.hints.contiguous_length.min(length);
        self.header.hints.remote_contiguous_length = self.header.hints.remote_contiguous_length.min(length);
        self.storage.flush_info(StoreInfo::new_truncate(crate::Store::Data, changeset.byte_length)).await?;
        self.tree.commit(changeset)?;
        self.flush_bitfield_and_tree_and_oplog(false).await?;
        Ok(AppendOutcome { length: self.tree.length, byte_length: self.tree.byte_length })
    }

    #[cfg(feature = "shared-core")]
    pub(crate) async fn append_session<A: AsRef<[u8]>, B: AsRef<[A]>>(
        &mut self,
        batch: B,
        key_pair: Option<&PartialKeypair>,
        unsigned: bool,
    ) -> Result<AppendOutcome, HypercoreError> {
        let readonly = self.readonly;
        self.readonly = false;
        let result = self.append_batch_with_options(
            batch,
            AppendOptions { key_pair, writable: unsigned, ..AppendOptions::default() },
        ).await;
        self.readonly = readonly;
        result
    }

    #[cfg(feature = "shared-core")]
    pub(crate) async fn truncate_session(
        &mut self,
        length: u64,
        fork: Option<u64>,
        key_pair: Option<&PartialKeypair>,
        unsigned: bool,
    ) -> Result<AppendOutcome, HypercoreError> {
        if unsigned {
            if fork.is_some_and(|candidate| candidate != self.tree.fork) {
                return Err(HypercoreError::InvalidOperation {
                    context: "Unsigned session truncation cannot change fork".into(),
                });
            }
            return self.truncate_branch(length).await;
        }
        let readonly = self.readonly;
        self.readonly = false;
        let result = self.truncate_with_options(
            length,
            TruncateOptions { fork, key_pair, ..TruncateOptions::default() },
        ).await;
        self.readonly = readonly;
        result
    }

    /// Gets basic info about the Hypercore.
    pub fn info(&self) -> Info {
        Info {
            key: self.key,
            discovery_key: self.discovery_key(),
            length: self.tree.length,
            byte_length: self.byte_length(),
            contiguous_length: self.header.hints.contiguous_length,
            fork: self.tree.fork,
            padding: self.padding() as u64,
            storage: None,
        }
    }

    /// Get core info including physical disk allocation when the storage backend exposes it.
    pub async fn info_with_storage(&self) -> Info {
        let mut info = self.info();
        if let Some((oplog, tree, blocks, bitfield)) = self.storage.disk_usage() {
            info.storage = Some(StorageUsage { oplog, tree, blocks, bitfield });
        }
        info
    }

    /// Appends a data slice to the hypercore.
    #[instrument(err, skip_all, fields(data_len = data.len()))]
    pub async fn append(&mut self, data: &[u8]) -> Result<AppendOutcome, HypercoreError> {
        self.ensure_open()?;
        self.append_batch_with_options(&[data], AppendOptions::default()).await
    }

    /// Appends a given batch of data slices to the hypercore.
    #[instrument(err, skip_all, fields(batch_len = batch.as_ref().len()))]
    pub async fn append_batch<A: AsRef<[u8]>, B: AsRef<[A]>>(
        &mut self,
        batch: B,
    ) -> Result<AppendOutcome, HypercoreError> {
        self.append_batch_with_options(batch, AppendOptions::default()).await
    }

    /// Append blocks with the same signature/key/max-length controls as Hypercore JS.
    #[instrument(err, skip_all, fields(batch_len = batch.as_ref().len()))]
    pub async fn append_batch_with_options<A: AsRef<[u8]>, B: AsRef<[A]>>(
        &mut self,
        batch: B,
        options: AppendOptions<'_>,
    ) -> Result<AppendOutcome, HypercoreError> {
        self.ensure_open()?;
        let batch = batch.as_ref();
        if self.repair_mode {
            return Err(HypercoreError::InvalidOperation { context: "Cannot append while repair mode is on".into() });
        }
        if self.readonly {
            return Err(HypercoreError::NotWritable);
        }
        if batch.is_empty() {
            self.flush().await?;
            return Ok(AppendOutcome { length: self.tree.length, byte_length: self.tree.byte_length });
        }

        let batch_blocks = u64::try_from(batch.len()).map_err(|_| HypercoreError::BadArgument {
            context: "Append batch length does not fit in u64".into(),
        })?;
        let new_length = self.tree.length.checked_add(batch_blocks).ok_or_else(|| HypercoreError::BadArgument {
            context: "Hypercore length overflow".into(),
        })?;
        if options.max_length.is_some_and(|max| new_length > max) {
            return Ok(AppendOutcome { length: self.tree.length, byte_length: self.tree.byte_length });
        }

        // Hypercore JS validates the encoded application value before its encryption
        // preappend hook adds the eight-byte fork padding. The encrypted storage block
        // may therefore be MAX_SUGGESTED_BLOCK_SIZE + PADDING bytes.
        for block in batch {
            if block.as_ref().len() > MAX_SUGGESTED_BLOCK_SIZE {
                return Err(HypercoreError::BadArgument {
                    context: format!("Appended block exceeds the maximum suggested block size ({MAX_SUGGESTED_BLOCK_SIZE} bytes)"),
                });
            }
        }

        if let Some(encryption) = self.encryption.as_ref() {
            let start = self.tree.length;
            let fork = self.header.tree.fork;
            let mut encoded = Vec::with_capacity(batch.len());
            for (offset, source) in batch.iter().enumerate() {
                let plain = source.as_ref();
                let encoded_len = plain.len().checked_add(DefaultEncryption::PADDING).ok_or_else(|| {
                    HypercoreError::BadArgument { context: "Encrypted block length overflow".into() }
                })?;
                let mut block = vec![0u8; encoded_len];
                block[DefaultEncryption::PADDING..].copy_from_slice(plain);
                encryption.encrypt(start + offset as u64, &mut block, fork)?;
                encoded.push(block);
            }
            self.append_encoded_batch(&encoded, options).await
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
            batch_length = batch_length.checked_add(changeset.append(data.as_ref())?).ok_or_else(|| {
                HypercoreError::BadArgument { context: "Append byte length overflow".into() }
            })?;
        }
        if self.manifest.as_ref().and_then(|manifest| manifest.prologue.as_ref()).is_some_and(|p| changeset.length < p.length) {
            return Err(HypercoreError::InvalidOperation { context: "Append is not consistent with manifest prologue".into() });
        }

        if let Some(signature) = options.signature {
            let verifier = self.verifier.as_ref().ok_or_else(|| HypercoreError::InvalidSignature {
                context: "Cannot verify an append signature before the core manifest is known".into(),
            })?;
            changeset.verify_and_set_signature(signature, verifier)?;
        } else if let Some(key_pair) = options.key_pair.or(self.key_pair.as_ref()) {
            let secret = key_pair.secret.as_ref().ok_or(HypercoreError::NotWritable)?;
            let verifier = self.verifier.as_ref().ok_or_else(|| HypercoreError::InvalidSignature {
                context: "Cannot sign an append before the core manifest is known".into(),
            })?;
            changeset.hash_and_sign(verifier, secret)?;
        } else if options.writable {
            changeset.hash = Some(changeset.hash());
            changeset.signature = None;
        } else {
            return Err(HypercoreError::NotWritable);
        }

        let info = self.block_store.append_batch(batch, batch_length, self.tree.byte_length);
        self.storage.flush_info(info).await?;

        let bitfield_update = BitfieldUpdate {
            drop: false,
            start: changeset.ancestors,
            length: changeset.batch_length,
        };
        let outcome = self.oplog.append_changeset(
            &changeset,
            Some(bitfield_update.clone()),
            false,
            &self.header,
        )?;
        self.storage.flush_infos(&outcome.infos_to_flush).await?;
        self.header = outcome.header;
        self.bitfield.update(&bitfield_update);
        update_contiguous_length(&mut self.header, &self.bitfield, &bitfield_update);
        self.tree.commit(changeset)?;

        if self.should_flush_bitfield_and_tree_and_oplog() {
            self.flush_bitfield_and_tree_and_oplog(false).await?;
        }

        #[cfg(feature = "replication")]
        {
            use tracing::trace;
            trace!(bitfield_update = ?bitfield_update, "Hypercore.append_batch emit DataUpgrade & Have");
            let _ = self.events.send(crate::replication::events::DataUpgrade {});
            let _ = self.events.send(crate::replication::events::Have::from(&bitfield_update));
            self.emit_group_update();
        }

        Ok(AppendOutcome { length: self.tree.length, byte_length: self.tree.byte_length })
    }

    #[cfg(feature = "replication")]
    /// Subscribe to core events relevant to replication
    pub fn event_subscribe(&self) -> async_broadcast::Receiver<crate::replication::events::Event> {
        self.events.channel.new_receiver()
    }

    #[cfg(feature = "replication")]
    fn emit_group_update(&self) {
        if let Some(group) = self.group {
            let _ = self.events.send(crate::replication::events::GroupUpdate {
                group,
                head: crate::replication::events::GroupHead {
                    key: self.key,
                    length: self.tree.length,
                    fork: self.tree.fork,
                },
            });
        }
    }

    /// Check if core has the block at the given `index` locally.
    #[instrument(ret, skip(self))]
    pub fn has(&self, index: u64) -> bool {
        self.bitfield.get(index)
    }

    /// Check whether every block in `[start, end)` is locally available.
    #[instrument(ret, skip(self))]
    pub fn has_range(&self, start: u64, end: u64) -> Result<bool, HypercoreError> {
        if end <= start { return Ok(true); }
        Ok(self.bitfield.has_range(start, end))
    }

    /// First locally available block at or after `start`. Used by the replication
    /// scheduler to answer large wants without scanning absent blocks one by one.
    #[cfg(feature = "replication")]
    pub(crate) fn next_available(&self, start: u64) -> Option<u64> {
        self.bitfield.index_of(true, start)
    }

    /// Encode local availability exactly like `Bitfield.want()` in Hypercore JS.
    /// Starts are 32-bit aligned and responses are split at 2,097,152-bit
    /// segment boundaries.
    #[cfg(feature = "replication")]
    pub(crate) fn availability_bitfields(&self, mut start: u64, mut length: u64) -> Vec<crate::messages::WireBitfield> {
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
                if end & 31 != 0 { end += 32 - (end & 31); }

                let from_word = (segment_offset / 32) as usize;
                let to_word = ((end / 32) as usize).min(allocated_words);
                let first_word = segment * (BITS_PER_SEGMENT / 32) + from_word as u64;
                let mut bitfield = Vec::with_capacity(to_word.saturating_sub(from_word));
                if from_word < allocated_words {
                    for word in 0..(to_word - from_word) {
                        bitfield.push(self.bitfield.word(first_word + word as u64));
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
        out
    }

    /// Read and decrypt a value at `index`, if it is locally available.
    #[instrument(err, skip(self))]
    pub async fn get(&mut self, index: u64) -> Result<Option<Vec<u8>>, HypercoreError> {
        self.ensure_open()?;
        if self.marking { self.mark_block(index, index + 1).await?; }
        let Some(mut block) = self.get_raw(index).await? else { return Ok(None) };
        if let Some(encryption) = self.encryption.as_ref() {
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
        self.ensure_open()?;
        if !self.bitfield.get(index) {
            #[cfg(feature = "replication")]
            {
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
        let data = match self.block_store.read(&byte_range, None) {
            Either::Right(value) => value,
            Either::Left(instruction) => {
                let info = self.storage.read_info(instruction).await?;
                match self.block_store.read(&byte_range, Some(info)) {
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

    /// Persist mark bits for `[start, end)`. Marks are independent of block availability.
    pub async fn mark_block(&mut self, start: u64, end: u64) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        // Hypercore JS treats an empty or reversed mark range as a no-op.
        if end <= start { return Ok(()); }
        self.marks.set_range(start, end - start, true);
        let infos = self.marks.flush();
        self.storage.flush_infos(&infos).await
    }

    /// Delete all persisted GC marks.
    pub async fn clear_markings(&mut self) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        let info = self.marks.clear_all();
        self.storage.flush_info(info).await
    }

    /// Start a mark-and-sweep pass. Existing marks are discarded first.
    pub async fn start_marking(&mut self) -> Result<(), HypercoreError> {
        self.ensure_open()?;
        if self.marking {
            return Err(HypercoreError::InvalidOperation { context: "Hypercore cannot be GC'ed when already in GC mode".into() });
        }
        self.clear_markings().await?;
        self.marking = true;
        Ok(())
    }

    /// Clear every locally stored, unmarked block and finish the mark-and-sweep pass.
    pub async fn sweep(&mut self) -> Result<ClearOutcome, HypercoreError> {
        self.ensure_open()?;
        let mut removed = 0u64;
        let mut prev = self.tree.length;
        while prev > 0 {
            let Some(mark) = self.marks.last_index_of(true, prev - 1) else {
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
    /// Hypercore 11.35.1 initializes the returned diff to `{ blocks: 0 }` but does not
    /// update it in `SessionState.clear`, so the observable block count is always zero.
    #[instrument(err, skip(self))]
    pub async fn clear_with_diff(&mut self, start: u64, end: u64) -> Result<ClearOutcome, HypercoreError> {
        self.clear_inner(start, end).await?;
        Ok(ClearOutcome { blocks: 0 })
    }

    async fn clear_inner(&mut self, start: u64, end: u64) -> Result<u64, HypercoreError> {
        self.ensure_open()?;
        if start >= end || start >= self.tree.length {
            return Ok(0);
        }
        let end = end.min(self.tree.length);
        let blocks = self.bitfield.count(start, end);

        // Match SessionState.clear in Hypercore JS: drop tree nodes along the
        // cleared block's proof path while neither side is needed by any locally
        // available block. This matters for sparse semantics and prevents a cleared
        // core from continuing to serve proof nodes that JS would have discarded.
        let mut tree_delete_indices = Vec::new();
        let mut iter = flat_tree::Iterator::new(start * 2);
        while !self.tree.roots.iter().any(|root| root.index == iter.index()) {
            let a = iter.index();
            let b = iter.sibling();
            iter.parent();

            let s = flat_tree::left_span(b) / 2;
            let e = flat_tree::right_span(b) / 2 + 1;
            let has = !(s <= start && e <= end) && self.bitfield.count(s, e) != 0;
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
        } else if let Some(index) = self.bitfield.last_index_of(true, start - 1) {
            index + 1
        } else {
            0
        };
        let clear_end = self.bitfield.index_of(true, end).unwrap_or(self.tree.length);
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

        let infos_to_flush = self.oplog.clear(start, end)?;
        self.storage.flush_infos(&infos_to_flush).await?;
        self.bitfield.set_range(start, end - start, false);

        if start < self.header.hints.contiguous_length {
            self.header.hints.contiguous_length = start;
        }

        if let Some((clear_offset, clear_length)) = clear_byte_range
            && clear_length != 0
        {
            self.storage.flush_info(self.block_store.clear(clear_offset, clear_length)).await?;
        }

        let tree_deletes = tree_clear_nodes
            .iter()
            .map(|(index, node)| self.tree.clear_node(*index, node.as_ref()))
            .collect::<Vec<_>>();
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
        self.tree.length
    }

    /// Signed length of this state. A normal session signs its committed tree head.
    pub const fn signed_length(&self) -> u64 {
        self.header.tree.length
    }

    /// Locally contiguous downloaded prefix, clamped to the current tree length.
    pub fn contiguous_length(&self) -> u64 {
        self.header.hints.contiguous_length.min(self.tree.length)
    }

    /// Highest contiguous remote prefix learned from peers on the current fork,
    /// clamped to this session's current tree length.
    pub fn remote_contiguous_length(&self) -> u64 {
        self.header.hints.remote_contiguous_length.min(self.tree.length)
    }

    /// Number of outstanding storage-recovery operations.
    pub const fn recovering(&self) -> u64 {
        self.header.hints.recovering
    }

    /// Whether the core opened with an incomplete Merkle root set and is restricted to repair operations.
    pub const fn repair_mode(&self) -> bool {
        self.repair_mode
    }

    #[cfg(feature = "replication")]
    pub(crate) async fn update_remote_contiguous_length(&mut self, length: u64) -> Result<bool, HypercoreError> {
        if length <= self.header.hints.remote_contiguous_length {
            return Ok(false);
        }
        self.header.hints.remote_contiguous_length = length;
        self.flush_bitfield_and_tree_and_oplog(false).await?;
        Ok(true)
    }

    /// Hypercore JS 11.35 currently exposes this as zero.
    pub const fn contiguous_byte_length(&self) -> u64 {
        0
    }

    /// Current logical byte length, excluding per-block encryption padding.
    pub fn byte_length(&self) -> u64 {
        let padding = self.padding() as u64;
        self.tree.byte_length.saturating_sub(self.tree.length.saturating_mul(padding))
    }

    /// Current authenticated/stored byte length, including encryption padding.
    pub const fn encoded_byte_length(&self) -> u64 {
        self.tree.byte_length
    }

    /// Encryption padding per block.
    pub fn padding(&self) -> usize {
        self.encryption.as_ref().map_or(0, |_| DefaultEncryption::PADDING)
    }

    /// Whether this core uses legacy public-key identity semantics.
    pub const fn compat(&self) -> bool { self.compat }

    /// Current fork.
    pub const fn fork(&self) -> u64 {
        self.tree.fork
    }

    /// Return the authentication manifest.
    pub fn manifest(&self) -> Option<&Manifest> {
        self.manifest.as_ref()
    }

    /// Return the canonical encoded manifest, matching `getManifest({ raw: true })`.
    pub fn manifest_raw(&self) -> Result<Option<Vec<u8>>, HypercoreError> {
        self.manifest.as_ref().map(crate::encode_manifest).transpose()
    }

    /// Access the local key pair when one is configured.
    pub fn key_pair(&self) -> Option<&PartialKeypair> {
        self.key_pair.as_ref()
    }

    /// Replace the session signing key pair. As in Hypercore JS this does not
    /// alter the core identity; the next signed mutation validates the key against
    /// the manifest and fails if it is not a declared signer.
    pub fn set_key_pair(&mut self, key_pair: Option<PartialKeypair>) {
        self.key_pair = key_pair;
    }

    /// Whether this session can sign normal local writes with its current key pair.
    pub const fn writable(&self) -> bool {
        self.writable
    }

    /// Whether mutation was explicitly disabled for this session.
    pub const fn readonly(&self) -> bool {
        self.readonly
    }

    /// Enable Hypercore's built-in block encryption using an application encryption key.
    pub fn set_encryption_key(&mut self, key: [u8; 32]) {
        self.encryption = Some(DefaultEncryption::new(key, &self.key, false, self.compat));
    }

    /// Enable Hypercore's built-in block encryption using an already-derived block key.
    pub fn set_block_encryption_key(&mut self, key: [u8; 32]) {
        self.encryption = Some(DefaultEncryption::new(key, &self.key, true, self.compat));
    }

    /// Disable block encryption for this session. Stored blocks are not rewritten.
    pub fn clear_encryption(&mut self) { self.encryption = None; }

    /// Derive the non-compat block encryption key used by current Hypercore JS.
    pub fn block_encryption_key(key: &[u8; 32], encryption_key: &[u8; 32]) -> [u8; 32] {
        DefaultEncryption::block_encryption_key(key, encryption_key)
    }

    /// Decode and install a canonical raw Hypercore manifest.
    pub async fn set_manifest_raw(&mut self, encoded: &[u8]) -> Result<bool, HypercoreError> {
        self.ensure_open()?;
        let manifest = crate::parse_manifest(encoded, None)?;
        self.set_manifest(manifest).await
    }

    /// Install and persist an authentication manifest learned out-of-band or from replication.
    ///
    /// The manifest is accepted only when it authenticates this core's already-known key.
    /// Existing, different authentication material is never replaced implicitly.
    pub async fn set_manifest(&mut self, manifest: Manifest) -> Result<bool, HypercoreError> {
        self.ensure_open()?;
        manifest.validate()?;

        if let Some(existing) = self.manifest.as_ref() {
            if existing == &manifest {
                return Ok(false);
            }
            return Err(HypercoreError::InvalidChecksum {
                context: "Cannot replace an authenticated Hypercore manifest".into(),
            });
        }

        let strict = crate::crypto::manifest_hash(&manifest)? == self.key;
        let compat = manifest.is_compat(&self.key);
        if !strict && !compat {
            return Err(HypercoreError::InvalidChecksum {
                context: "Manifest does not authenticate Hypercore key".into(),
            });
        }

        let compat = !strict && compat;
        let verifier = Verifier::new(manifest.clone(), self.key, compat, self.legacy)?;
        self.compat = compat;
        if let Some(encryption) = self.encryption.as_mut() {
            encryption.reload(&self.key, compat);
        }
        self.header.manifest = Some(manifest.clone());
        self.manifest = Some(manifest);
        self.verifier = Some(verifier);

        // Persist all pending tree/bitfield state before rotating the oplog header; rotating the
        // header truncates oplog entries and must therefore be atomic with their materialization.
        self.flush_bitfield_and_tree_and_oplog(false).await?;
        Ok(true)
    }

    /// Read local user data associated with this core. User data is not authenticated or replicated.
    pub fn get_user_data(&self, key: &str) -> Option<&[u8]> {
        self.header.user_data(key)
    }

    /// Set or delete local user data. Passing `None` deletes the key.
    pub async fn set_user_data(&mut self, key: impl Into<String>, value: Option<Vec<u8>>) -> Result<bool, HypercoreError> {
        self.ensure_open()?;
        let key = key.into();
        let existing = self.header.user_data(&key);
        if existing == value.as_deref() {
            return Ok(false);
        }

        self.header.set_user_data(key, value);
        // User data is local state. Persist it immediately in the rotated header instead of
        // abusing an oplog value as a deletion sentinel (empty buffers are valid values).
        self.flush_bitfield_and_tree_and_oplog(false).await?;
        Ok(true)
    }

    /// Return the authenticated tree hash at `length`.
    pub async fn tree_hash(&mut self, length: u64) -> Result<[u8; 32], HypercoreError> {
        self.ensure_open()?;
        if length > self.tree.length {
            return Err(HypercoreError::BadArgument { context: "tree_hash length exceeds core length".into() });
        }
        let changeset = self.changeset_at(length, self.tree.fork).await?;
        changeset.hash().as_ref().try_into().map_err(|_| HypercoreError::InvalidChecksum {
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
        flat_tree::full_roots(length.checked_mul(2).ok_or_else(|| HypercoreError::BadArgument {
            context: "Upgradeable tree length overflow".into(),
        })?, &mut roots);
        let instructions = roots
            .into_iter()
            .map(|index| StoreInfoInstruction::new_content_allow_miss(crate::Store::Tree, index * 40, 40))
            .collect::<Vec<_>>();
        let infos = self.storage.read_infos_to_vec(&instructions).await?;
        Ok(infos.iter().all(|info| !info.miss))
    }

    /// Return the exact bytes signed by Hypercore for the tree at `length`/`fork`.
    pub async fn signable(&mut self, length: u64, fork: u64) -> Result<Box<[u8]>, HypercoreError> {
        self.ensure_open()?;
        if length > self.tree.length {
            return Err(HypercoreError::BadArgument { context: "signable length exceeds core length".into() });
        }
        let changeset = self.changeset_at(length, fork).await?;
        let hash = changeset.hash();
        Ok(crate::crypto::signable_tree(&self.key, &hash, length, fork))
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
            return Err(HypercoreError::BadArgument {
                context: "Partial signature length exceeds core length".into(),
            });
        }

        let signature = signature
            .or(self.tree.signature.as_deref())
            .ok_or_else(|| HypercoreError::InvalidSignature {
                context: "Partial signature requires an authenticated tree signature".into(),
            })?;
        let raw: [u8; 64] = if signature.len() == 64 {
            signature.try_into().expect("length checked")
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
                .create_proof(None, None, None, Some(RequestUpgrade { start: from, length: to - from }))
                .await?
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "Could not create partial-signature upgrade proof".into(),
                })?;
            proof.upgrade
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
        self.ensure_open()?;
        if bytes > self.byte_length() {
            return Ok(None);
        }

        let padding = self.padding() as u64;
        match self.tree.logical_seek(bytes, padding, None)? {
            Either::Right(value) => Ok(value),
            Either::Left(mut instructions) => {
                let mut infos = Vec::new();
                loop {
                    infos.extend(self.storage.read_infos_to_vec(&instructions).await?);
                    match self.tree.logical_seek(bytes, padding, Some(&infos))? {
                        Either::Right(value) => return Ok(value),
                        Either::Left(next) => instructions = next,
                    }
                }
            }
        }
    }

    /// Truncate to `length` and increment the fork, matching Hypercore JS defaults.
    pub async fn truncate(&mut self, length: u64) -> Result<AppendOutcome, HypercoreError> {
        self.ensure_open()?;
        self.truncate_with_options(length, TruncateOptions::default()).await
    }

    /// Truncate with explicit fork/signature/key controls.
    pub async fn truncate_with_options(
        &mut self,
        length: u64,
        options: TruncateOptions<'_>,
    ) -> Result<AppendOutcome, HypercoreError> {
        self.ensure_open()?;
        if self.repair_mode {
            return Err(HypercoreError::InvalidOperation { context: "Cannot truncate while repair mode is on".into() });
        }
        let fork = options.fork.unwrap_or_else(|| self.tree.fork.wrapping_add(1));
        if self.readonly && (length > 0 || fork != self.tree.fork) {
            return Err(HypercoreError::NotWritable);
        }
        if length > self.tree.length {
            return Err(HypercoreError::InvalidOperation {
                context: format!("Not a truncation, {length} must be less or equal to {}", self.tree.length),
            });
        }
        if self.manifest.as_ref().and_then(|manifest| manifest.prologue.as_ref()).is_some_and(|p| length < p.length) {
            return Err(HypercoreError::InvalidOperation { context: "Truncation breaks manifest prologue".into() });
        }

        let old_length = self.tree.length;
        let mut changeset = self.changeset_at(length, fork).await?;
        changeset.fork = fork;
        changeset.upgraded = true;

        if let Some(signature) = options.signature {
            let verifier = self.verifier.as_ref().ok_or_else(|| HypercoreError::InvalidSignature {
                context: "Cannot verify a truncation signature before the core manifest is known".into(),
            })?;
            changeset.verify_and_set_signature(signature, verifier)?;
        } else if length == 0 && fork == self.tree.fork
            && options.key_pair.or(self.key_pair.as_ref()).and_then(|pair| pair.secret.as_ref()).is_none()
        {
            // Hypercore JS permits the one non-writable truncation that cannot create a
            // new authenticated history: truncating to zero without changing the fork.
            // Test this before trying the public-only default key pair: SessionState.truncate
            // only signs when an actual secret key exists.
            changeset.hash = Some(changeset.hash());
            changeset.signature = None;
        } else if let Some(key_pair) = options.key_pair.or(self.key_pair.as_ref()) {
            let secret = key_pair.secret.as_ref().ok_or(HypercoreError::NotWritable)?;
            let verifier = self.verifier.as_ref().ok_or_else(|| HypercoreError::InvalidSignature {
                context: "Cannot sign a truncation before the core manifest is known".into(),
            })?;
            changeset.hash_and_sign(verifier, secret)?;
        } else {
            return Err(HypercoreError::NotWritable);
        }

        let drop = BitfieldUpdate { drop: true, start: length, length: old_length - length };
        let outcome = self.oplog.append_changeset(&changeset, Some(drop.clone()), false, &self.header)?;
        self.storage.flush_infos(&outcome.infos_to_flush).await?;
        self.header = outcome.header;
        self.bitfield.update(&drop);
        if length < self.header.hints.contiguous_length {
            self.header.hints.contiguous_length = length;
            self.header.hints.remote_contiguous_length =
                self.header.hints.remote_contiguous_length.min(length);
        }
        self.storage.flush_info(StoreInfo::new_truncate(crate::Store::Data, changeset.byte_length)).await?;
        self.tree.commit(changeset)?;
        self.flush_bitfield_and_tree_and_oplog(false).await?;

        #[cfg(feature = "replication")]
        {
            let _ = self.events.send(crate::replication::events::DataUpgrade {});
            self.emit_group_update();
        }

        Ok(AppendOutcome { length: self.tree.length, byte_length: self.tree.byte_length })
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
        self.create_proof_with_manifest(block, hash, seek, upgrade, false).await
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
        self.ensure_open()?;
        let mut upgrade = upgrade;
        if let (Some(prologue), Some(upgrade)) = (
            self.manifest.as_ref().and_then(|manifest| manifest.prologue.as_ref()),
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
                manifest: if include_manifest { self.manifest.clone() } else { None },
            }));
        }

        let valueless_proof = self
            .create_valueless_proof(block, hash, seek, upgrade)
            .await?;
        let value = if let Some(block) = valueless_proof.block.as_ref() {
            match self.get_raw(block.index).await? {
                Some(value) => Some(value),
                None => return Ok(None),
            }
        } else {
            None
        };
        let mut proof = valueless_proof.into_proof(value);
        if include_manifest {
            proof.manifest = self.manifest.clone();
        }
        Ok(Some(proof))
    }

    fn validate_prologue_upgrade(
        proof: &Proof,
        verifier: &Verifier,
    ) -> Result<(), HypercoreError> {
        let (Some(prologue), Some(upgrade)) = (verifier.manifest().prologue.as_ref(), proof.upgrade.as_ref()) else {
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
        let block_proof_index = flat_tree::right_span(tree_node_index) / 2;
        let proof = self
            .create_proof_with_manifest(
                None,
                None,
                None,
                Some(RequestUpgrade { start: 0, length: block_proof_index + 1 }),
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
        let discovery_key: [u8; 32] = remote_proof[..32]
            .try_into()
            .expect("length checked above");
        if discovery_key != self.discovery_key() {
            return Ok(false);
        }

        let (data, rest) = WireData::decode(&remote_proof[32..])?;
        if !rest.is_empty() || data.request != 0 {
            return Err(HypercoreError::BadArgument {
                context: "Invalid fully remote proof framing".into(),
            });
        }
        let proof = data.into_proof();

        // The repair helper in JS authenticates against the core's stored auth
        // record, rather than trusting authentication material carried by the
        // remote proof itself.
        let verifier = self.verifier.clone().ok_or_else(|| HypercoreError::InvalidSignature {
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
        // JS persists the upgrade nodes supplied by the proof, not every derived
        // parent in the verification batch.
        for node in &upgrade.nodes {
            self.tree.add_node(node.clone());
        }
        let infos = self.tree.flush();
        self.storage.flush_infos(&infos).await?;
        drop(verified);
        Ok(true)
    }

    #[cfg(feature = "replication")]
    async fn authenticate_local_conflict_prefix(&mut self, length: u64) -> Result<(), HypercoreError> {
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
    async fn repair_local_conflict_prefix(&mut self, proof: &Proof) -> Result<bool, HypercoreError> {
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
        let staged = self.tree.stage_repair_nodes(&upgrade.nodes);
        if self.authenticate_local_conflict_prefix(upgrade.length).await.is_err() {
            self.tree.rollback_repair_nodes(staged);
            return Ok(false);
        }

        let infos = self.tree.flush_nodes();
        self.storage.flush_infos(&infos).await?;
        Ok(true)
    }

    /// Check an unsolicited same-fork root proof for an authenticated history conflict.
    ///
    /// Hypercore JS uses a boolean return both for "ignore this invalid conflict
    /// proof" and for a real conflict whose side effects have already run. Keep
    /// those states distinct here so callers cannot report a false conflict.
    #[cfg(feature = "replication")]
    pub(crate) async fn check_conflict(&mut self, proof: &Proof) -> Result<ConflictCheck, HypercoreError> {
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

        match self.authenticate_local_conflict_prefix(upgrade.length).await {
            Ok(()) => {}
            Err(HypercoreError::InvalidOperation { .. }) if self.repair_mode => {
                return if self.repair_local_conflict_prefix(proof).await? {
                    Ok(ConflictCheck::NoConflict)
                } else {
                    Ok(ConflictCheck::Invalid)
                };
            }
            Err(_) => return Ok(ConflictCheck::Invalid),
        }

        let local_hash = self.tree_hash(upgrade.length).await?;
        let remote_hash: [u8; 32] = hypercore_schema::Hash::tree(&upgrade.nodes)
            .as_bytes()
            .try_into()
            .map_err(|_| HypercoreError::InvalidChecksum {
                context: "Remote tree hash was not 32 bytes".into(),
            })?;
        Ok(if local_hash == remote_hash {
            ConflictCheck::NoConflict
        } else {
            ConflictCheck::Conflict
        })
    }

    /// Verify the signed head of a newer fork and initialize common-ancestor discovery.
    #[cfg(feature = "replication")]
    pub(crate) async fn verify_reorg(&mut self, proof: &Proof) -> Result<ReorgBatch, HypercoreError> {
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

        if self.manifest.is_none() {
            if let Some(manifest) = proof.manifest.as_ref() {
                self.set_manifest(manifest.clone()).await?;
            }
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

        if ancestors < old_length {
            let clear_offset = if ancestors == old_length {
                old_byte_length
            } else {
                self.byte_offset(ancestors).await?
            };
            if old_byte_length > clear_offset {
                self.storage
                    .flush_info(self.block_store.clear(clear_offset, old_byte_length - clear_offset))
                    .await?;
            }
        }

        let drop = BitfieldUpdate {
            drop: true,
            start: ancestors,
            length: old_length.saturating_sub(ancestors),
        };
        let outcome = self.oplog.append_changeset(
            &changeset,
            (drop.length > 0).then_some(drop.clone()),
            false,
            &self.header,
        )?;
        self.storage.flush_infos(&outcome.infos_to_flush).await?;
        self.header = outcome.header;

        if drop.length > 0 {
            self.bitfield.update(&drop);
        }
        if ancestors < self.header.hints.contiguous_length {
            self.header.hints.contiguous_length = ancestors;
            self.header.hints.remote_contiguous_length =
                self.header.hints.remote_contiguous_length.min(changeset.length);
        }

        self.tree.commit(changeset)?;
        self.flush_bitfield_and_tree_and_oplog(false).await?;

        #[cfg(feature = "shared-core")]
        self.lower_snapshot_reorg_limits(ancestors);

        #[cfg(feature = "replication")]
        {
            let _ = self.events.send(crate::replication::events::DataUpgrade {});
            if drop.length > 0 {
                let _ = self.events.send(crate::replication::events::Have::from(&drop));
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

        if changeset.upgraded && changeset.length <= self.tree.length {
            if !self.downgrade_changeset(&mut changeset).await? {
                return Ok(false);
            }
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
            let manifest = proof.manifest.as_ref().expect("learned_manifest implies manifest");
            if crate::crypto::manifest_hash(manifest)? != self.key {
                return Err(HypercoreError::InvalidChecksum {
                    context: "Manifest hash does not match core key".into(),
                });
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
            let info_to_flush = self.block_store.put(block_value, byte_offset);
            self.storage.flush_info(info_to_flush).await?;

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
        let outcome = self.oplog.append_changeset(
            &changeset,
            bitfield_update.clone(),
            false,
            &self.header,
        )?;
        self.storage.flush_infos(&outcome.infos_to_flush).await?;
        self.header = outcome.header;

        if let Some(bitfield_update) = &bitfield_update {
            // Write to bitfield
            self.bitfield.update(bitfield_update);

            // Contiguous length is known only now
            update_contiguous_length(&mut self.header, &self.bitfield, bitfield_update);
        }

        // Commit changeset to in-memory tree
        let was_upgraded = changeset.upgraded;
        self.tree.commit(changeset)?;

        if learned_manifest {
            if let Some(manifest) = proof.manifest.as_ref() {
                let strict = crate::crypto::manifest_hash(manifest)? == self.key;
                if strict || (was_upgraded && manifest.is_compat(&self.key)) {
                    self.set_manifest(manifest.clone()).await?;
                }
            }
        }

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
        let merkle_tree_index = index.checked_mul(2).ok_or_else(|| HypercoreError::BadArgument {
            context: "Missing-nodes block index overflow".into(),
        })?;
        self.missing_nodes_from_merkle_tree_index(merkle_tree_index).await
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
        let Some(key_pair) = self.key_pair.as_mut() else {
            self.writable = false;
            return Ok(false);
        };
        if key_pair.secret.is_none() {
            self.writable = false;
            return Ok(false);
        }
        key_pair.secret = None;
        // Hypercore 11 oplog headers only carry `keyPair` when the writable
        // secret is present. Keep the public-only pair in this Rust session, but
        // remove the persisted key-pair record entirely.
        self.header.key_pair = None;
        self.writable = false;
        // Clear both header slots so the secret cannot survive in the stale slot.
        self.flush_bitfield_and_tree_and_oplog(true).await?;
        Ok(true)
    }

    async fn tree_storage_node(
        &mut self,
        index: u64,
    ) -> Result<Option<hypercore_schema::Node>, HypercoreError> {
        match self.tree.storage_node(index, None)? {
            Either::Right(node) => Ok(node),
            Either::Left(mut instruction) => {
                loop {
                    let infos = self.storage.read_infos_to_vec(&[instruction]).await?;
                    match self.tree.storage_node(index, Some(&infos))? {
                        Either::Right(node) => return Ok(node),
                        Either::Left(next) => instruction = next,
                    }
                }
            }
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

    async fn changeset_at(&mut self, length: u64, fork: u64) -> Result<MerkleTreeChangeset, HypercoreError> {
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
    async fn verify_proof(
        &mut self,
        proof: &Proof,
    ) -> Result<MerkleTreeChangeset, HypercoreError> {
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

    async fn flush_bitfield_and_tree_and_oplog(
        &mut self,
        clear_traces: bool,
    ) -> Result<(), HypercoreError> {
        let infos = self.bitfield.flush();
        self.storage.flush_infos(&infos).await?;
        let infos = self.tree.flush();
        self.storage.flush_infos(&infos).await?;
        let infos = self.oplog.flush(&self.header, clear_traces)?;
        self.storage.flush_infos(&infos).await?;
        Ok(())
    }
}

fn update_contiguous_length(
    header: &mut Header,
    bitfield: &Bitfield,
    bitfield_update: &BitfieldUpdate,
) {
    let end = bitfield_update.start + bitfield_update.length;
    let mut c = header.hints.contiguous_length;
    if bitfield_update.drop {
        if c <= end && c > bitfield_update.start {
            c = bitfield_update.start;
        }
    } else if c <= end && c >= bitfield_update.start {
        c = end;
        while bitfield.get(c) {
            c += 1;
        }
    }

    if c != header.hints.contiguous_length {
        header.hints.contiguous_length = c;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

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
                Some(RequestSeek { bytes: u64::MAX, padding: u64::MAX }),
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
                Some(RequestSeek { bytes: 8, padding: 0 }),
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
                Some(RequestSeek { bytes: 10, padding: 0 }),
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
                Some(RequestSeek { bytes: 13, padding: 0 }),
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
                Some(RequestSeek { bytes: 7, padding: 1 }),
                None,
            )
            .await?
            .unwrap();
        let block = proof.block.unwrap();
        let seek = proof.seek.unwrap();
        assert_eq!(proof.upgrade, None);
        assert_eq!(
            block.nodes.iter().map(|node| node.index).collect::<Vec<_>>(),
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
                Some(RequestSeek { bytes: 26, padding: 0 }),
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
                Some(RequestSeek { bytes: 13, padding: 0 }),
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
                Some(RequestSeek { bytes: 13, padding: 0 }),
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
                Some(RequestBlock { index: u64::MAX, nodes: u64::MAX }),
                None,
                Some(RequestSeek { bytes: u64::MAX, padding: u64::MAX }),
                Some(RequestUpgrade { start: 0, length: 1 }),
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
    async fn shorter_upgrade_rejects_before_signature_verification_like_js() -> Result<(), HypercoreError> {
        let signing_key = generate_signing_key();
        let key_pair = PartialKeypair {
            public: signing_key.verifying_key(),
            secret: Some(signing_key),
        };
        let mut remote = create_hypercore_with_data_and_key_pair(1, key_pair.clone()).await?;
        let mut local = create_hypercore_with_data_and_key_pair(2, key_pair).await?;

        let mut proof = remote
            .create_proof(None, None, None, Some(RequestUpgrade { start: 0, length: 1 }))
            .await?
            .expect("upgrade proof");
        let signature = proof
            .upgrade
            .as_mut()
            .and_then(|upgrade| upgrade.signature.as_mut())
            .expect("signed upgrade");
        signature[0] ^= 0x80;

        // Hypercore JS 11.35.1 rejects this shape in MerkleTree.verify before it
        // reaches downgrade/signature verification: `Expected node 5, got node 0`.
        let error = local.verify_and_apply_proof(&proof).await.expect_err("shorter upgrade should reject");
        assert!(matches!(error, HypercoreError::InvalidOperation { ref context } if context == "Expected node 5, got node 0"));
        assert_eq!(local.length(), 2);
        Ok(())
    }

    #[cfg(feature = "replication")]
    #[async_std::test]
    async fn reorg_finds_common_ancestor_and_keeps_remote_suffix_sparse() -> Result<(), HypercoreError> {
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
                Some(RequestUpgrade { start: 0, length: remote.length() }),
                true,
            )
            .await?
            .expect("fork proof");
        let mut reorg = local.verify_reorg(&initial).await?;

        while let Some(want) = reorg.want {
            let proof = remote
                .create_proof(
                    None,
                    Some(RequestBlock { index: 2 * want.start, nodes: want.nodes }),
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

    #[async_std::test]
    async fn proof_upgrade_inside_prologue_expands_to_full_prologue() -> Result<(), HypercoreError> {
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
                Some(RequestUpgrade { start: 3, length: 1 }),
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
            prologue: Some(crate::crypto::ManifestPrologue { hash: prologue_hash, length: 8 }),
            linked: None,
            user_data: None,
        };
        let storage = Storage::new_memory().await?;
        let verifier_core = Hypercore::new(
            storage,
            HypercoreOptions { manifest: Some(manifest), compat: Some(false), ..HypercoreOptions::new() },
        )
        .await?;

        let mut proof = source
            .create_proof(None, None, None, Some(RequestUpgrade { start: 0, length: 8 }))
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
            active: true,
                ..HypercoreOptions::new()
            },
        )
        .await?;
        assert!(repair.recover_from_remote_proof(&remote).await?);
        Ok(())
    }

    #[async_std::test]
    async fn explicit_readonly_blocks_append_overrides_but_allows_zero_same_fork_truncate() -> Result<(), HypercoreError> {
        let storage = Storage::new_memory().await?;
        let mut options = HypercoreOptions::new();
        options.writable = false;
        let mut core = Hypercore::new(storage, options).await?;
        assert!(core.readonly());
        assert!(!core.writable());

        assert!(matches!(core.append(b"x").await, Err(HypercoreError::NotWritable)));
        assert!(matches!(
            core.append_batch_with_options(&[b"x".as_slice()], AppendOptions { writable: true, ..AppendOptions::default() }).await,
            Err(HypercoreError::NotWritable)
        ));

        let fork = core.fork();
        core.truncate_with_options(0, TruncateOptions { fork: Some(fork), ..TruncateOptions::default() }).await?;
        assert_eq!(core.fork(), fork);
        Ok(())
    }

    #[cfg(feature = "replication")]
    #[async_std::test]
    async fn availability_bitfields_match_js_segment_growth() -> Result<(), HypercoreError> {
        let storage = Storage::new_memory().await?;
        let mut core = Hypercore::new(storage, HypercoreOptions::new()).await?;

        // A fresh JS bitfield always has segment 0 with 1,024 words.
        let initial = core.availability_bitfields(0, 2_097_152);
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].bitfield.len(), 1_024);

        // Crossing page 1 grows segment 0 by x4, not merely to two pages.
        core.bitfield.set(32_768, true);
        let grown = core.availability_bitfields(0, 2_097_152);
        assert_eq!(grown[0].bitfield.len(), 4_096);

        // A non-zero segment, once present, is allocated at full segment size.
        core.bitfield.set(2_097_152, true);
        let second = core.availability_bitfields(2_097_152, 32);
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
            active: true,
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
