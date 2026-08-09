use std::fmt::Debug;
#[cfg(feature = "cache")]
use std::time::Duration;
use tracing::instrument;

#[cfg(feature = "cache")]
use crate::common::cache::CacheOptions;
use crate::{Hypercore, HypercoreError, Manifest, PartialKeypair, Storage, core::HypercoreOptions};

/// Build CacheOptions.
#[cfg(feature = "cache")]
#[derive(Debug)]
pub struct CacheOptionsBuilder(CacheOptions);

#[cfg(feature = "cache")]
impl Default for CacheOptionsBuilder {
    fn default() -> Self { Self::new() }
}

#[cfg(feature = "cache")]
impl CacheOptionsBuilder {
    /// Create cache options with defaults.
    pub fn new() -> Self { Self(CacheOptions::new()) }
    /// Set cache time to live.
    pub fn time_to_live(mut self, value: Duration) -> Self { self.0.time_to_live = Some(value); self }
    /// Set cache time to idle.
    pub fn time_to_idle(mut self, value: Duration) -> Self { self.0.time_to_idle = Some(value); self }
    /// Set cache max capacity in bytes.
    pub fn max_capacity(mut self, value: u64) -> Self { self.0.max_capacity = Some(value); self }
    pub(crate) fn build(self) -> CacheOptions { self.0 }
}

/// Build a Hypercore instance.
#[derive(Debug)]
pub struct HypercoreBuilder {
    storage: Storage,
    options: HypercoreOptions,
}

impl HypercoreBuilder {
    /// Create a builder using `storage`.
    pub fn new(storage: Storage) -> Self {
        Self { storage, options: HypercoreOptions::new() }
    }

    /// Set the local Ed25519 key pair.
    pub fn key_pair(mut self, key_pair: PartialKeypair) -> Self {
        self.options.key_pair = Some(key_pair);
        self
    }

    /// Set the expected 32-byte Hypercore key.
    ///
    /// On an existing core this is checked against storage. On empty storage a
    /// key alone creates a read-only core whose manifest may be learned later.
    pub fn key(mut self, key: [u8; 32]) -> Self {
        self.options.key = Some(key);
        self
    }

    /// Set an explicit Hypercore authentication manifest.
    pub fn manifest(mut self, manifest: Manifest) -> Self {
        self.options.manifest = Some(manifest);
        self
    }

    /// Use legacy public-key identity/signing semantics.
    pub fn compat(mut self, compat: bool) -> Self {
        self.options.compat = Some(compat);
        self
    }

    /// Enable ultra-legacy compat signatures without the TREE domain header.
    pub fn legacy(mut self, legacy: bool) -> Self {
        self.options.legacy = legacy;
        self
    }

    /// Make the session read-only even if a secret key is available.
    pub fn writable(mut self, writable: bool) -> Self {
        self.options.writable = writable;
        self
    }


    /// Configure Hypercore's built-in XSalsa20 block encryption with an application encryption key.
    pub fn encryption_key(mut self, key: [u8; 32]) -> Self {
        self.options.encryption_key = Some(key);
        self.options.encryption_is_block_key = false;
        self
    }

    /// Configure Hypercore's built-in encryption using an already-derived block key.
    pub fn block_encryption_key(mut self, key: [u8; 32]) -> Self {
        self.options.encryption_key = Some(key);
        self.options.encryption_is_block_key = true;
        self
    }

    /// Set whether missing-data reads should wait by default.
    pub fn wait(mut self, wait: bool) -> Self {
        self.options.wait = wait;
        self
    }

    /// Set the default missing-data request timeout in milliseconds. Zero disables it.
    pub fn timeout(mut self, timeout_ms: u64) -> Self {
        self.options.timeout_ms = timeout_ms;
        self
    }

    /// Set the initial replication activity state.
    pub fn active(mut self, active: bool) -> Self {
        self.options.active = active;
        self
    }

    /// Register the core with a persistent 32-byte group key.
    pub fn group(mut self, group: [u8; 32]) -> Self {
        self.options.group = Some(group);
        self
    }

    /// Require an existing core instead of creating on empty storage.
    pub fn open(mut self, open: bool) -> Self {
        self.options.open = open;
        self
    }

    /// Set node cache options.
    #[cfg(feature = "cache")]
    pub fn node_cache_options(mut self, builder: CacheOptionsBuilder) -> Self {
        self.options.node_cache_options = Some(builder.build());
        self
    }

    /// Open or create the Hypercore.
    #[instrument(err, skip_all)]
    pub async fn build(self) -> Result<Hypercore, HypercoreError> {
        Hypercore::new(self.storage, self.options).await
    }
}
