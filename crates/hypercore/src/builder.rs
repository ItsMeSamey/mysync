use std::fmt::Debug;
use std::future::Future;
#[cfg(feature = "cache")]
use std::time::Duration;
use tracing::instrument;

#[cfg(feature = "cache")]
use crate::common::cache::CacheOptions;
#[cfg(feature = "shared-core")]
use crate::replication::SessionGcHook;
use crate::{
    Hypercore, HypercoreError, Manifest, PartialKeypair, Storage,
    core::{CompatibilityProfile, GlobalCache, HypercoreOptions, PreopenFuture},
};

/// Build CacheOptions.
#[cfg(feature = "cache")]
#[derive(Debug)]
pub struct CacheOptionsBuilder(CacheOptions);

#[cfg(feature = "cache")]
impl Default for CacheOptionsBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "cache")]
impl CacheOptionsBuilder {
    /// Create cache options with defaults.
    pub fn new() -> Self {
        Self(CacheOptions::new())
    }
    /// Set cache time to live.
    pub fn time_to_live(mut self, value: Duration) -> Self {
        self.0.time_to_live = Some(value);
        self
    }
    /// Set cache time to idle.
    pub fn time_to_idle(mut self, value: Duration) -> Self {
        self.0.time_to_idle = Some(value);
        self
    }
    /// Set cache max capacity in bytes.
    pub fn max_capacity(mut self, value: u64) -> Self {
        self.0.max_capacity = Some(value);
        self
    }
    pub(crate) fn build(self) -> CacheOptions {
        self.0
    }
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
        Self {
            storage,
            options: HypercoreOptions::new(),
        }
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

    /// Select strict JS 11.35.4-compatible behavior or corrected behavior.
    pub fn compatibility_profile(mut self, profile: CompatibilityProfile) -> Self {
        self.options.compatibility_profile = profile;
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
    ///
    /// When omitted, strong roots default active and weak roots default inactive,
    /// matching Hypercore JS constructor semantics.
    pub fn active(mut self, active: bool) -> Self {
        self.options.active = Some(active);
        self
    }

    /// Create the root Hypercore session as a weak reference.
    ///
    /// Weak roots do not keep the high-level shared Core alive and default to
    /// inactive replication unless [`HypercoreBuilder::active`] is supplied.
    pub fn weak(mut self, weak: bool) -> Self {
        self.options.weak = weak;
        self
    }

    /// Eagerly request compatible newer remote heads. Defaults to true.
    pub fn eager_upgrade(mut self, eager_upgrade: bool) -> Self {
        self.options.eager_upgrade = eager_upgrade;
        self
    }

    /// Permit replication to follow authenticated higher forks. Defaults to true.
    pub fn allow_fork(mut self, allow_fork: bool) -> Self {
        self.options.allow_fork = allow_fork;
        self
    }

    #[cfg(feature = "shared-core")]
    /// Use Hypercore's `SMALL_WANTS` request batching for newly attached peers.
    ///
    /// This Rust-specific override takes precedence over the process-global mode
    /// selected through [`crate::enable`].
    pub fn small_wants(mut self, small_wants: bool) -> Self {
        self.options.small_wants = Some(small_wants);
        self
    }

    /// Accept and advertise unsolicited proof pushes.
    pub fn allow_push(mut self, allow_push: bool) -> Self {
        self.options.allow_push = allow_push;
        self
    }

    /// Suppress ordinary active downloads while still serving uploads.
    pub fn push_only(mut self, push_only: bool) -> Self {
        self.options.push_only = push_only;
        self
    }

    /// Keep the latest remote block eligible for eager scheduling.
    pub fn always_latest_block(mut self, always_latest_block: bool) -> Self {
        self.options.always_latest_block = always_latest_block;
        self
    }

    /// Delay before an inactive core stops advertising `downloading`.
    /// Hypercore JS defaults this to a randomized 20-40 second linger.
    pub fn not_downloading_linger(mut self, milliseconds: u64) -> Self {
        self.options.not_downloading_linger_ms = Some(milliseconds);
        self
    }

    /// Configure the minimum and maximum per-peer inflight request window.
    pub fn inflight_range(mut self, min: usize, max: usize) -> Self {
        self.options.min_inflight = min;
        self.options.max_inflight = max;
        self
    }

    /// Register the core with a persistent 32-byte group key.
    pub fn group(mut self, group: [u8; 32]) -> Self {
        self.options.group = Some(group);
        self
    }

    /// Attach an opaque application-owned cache object to the underlying Core.
    ///
    /// The value is shared by all sessions and is never interpreted by Hypercore,
    /// matching pinned JS `globalCache`.
    pub fn global_cache<T>(mut self, cache: T) -> Self
    where
        T: std::any::Any + Send + Sync + 'static,
    {
        self.options.global_cache = Some(GlobalCache::new(cache));
        self
    }

    /// Attach an already-erased opaque cache value.
    ///
    /// This is primarily useful to typed factories such as [`crate::Corestore`] that
    /// need to forward a caller-owned `globalCache` without wrapping the wrapper.
    pub fn global_cache_value(mut self, cache: GlobalCache) -> Self {
        self.options.global_cache = Some(cache);
        self
    }

    /// Await a pre-open barrier before Hypercore touches resume/create storage.
    ///
    /// This matches pinned JS Core `opts.preopen`, whose promise is awaited as the
    /// first step of `_tryOpen`. A rejected barrier aborts opening unchanged.
    pub fn preopen<Fut>(mut self, preopen: Fut) -> Self
    where
        Fut: Future<Output = Result<(), HypercoreError>> + Send + 'static,
    {
        self.options.preopen = Some(PreopenFuture::new(preopen));
        self
    }

    #[cfg(feature = "shared-core")]
    /// Register the inherited session-removal callback used by Hypercore JS `ongc`.
    ///
    /// Rust uses a zero-argument callback: capture any typed state needed by the
    /// callback rather than receiving a dynamically typed session object.
    pub fn ongc(mut self, callback: impl Fn() + Send + Sync + 'static) -> Self {
        self.options.ongc = Some(SessionGcHook::new(callback));
        self
    }

    /// Persist one local user-data entry while opening the core.
    ///
    /// This is the Rust builder equivalent of Hypercore JS constructor
    /// `options.userData`. Entries are local metadata and are not replicated.
    pub fn user_data(mut self, key: impl Into<String>, value: impl AsRef<[u8]>) -> Self {
        self.options
            .user_data
            .push((key.into(), value.as_ref().to_vec()));
        self
    }

    /// Require an existing core instead of creating on empty storage.
    pub fn open(mut self, open: bool) -> Self {
        self.options.open = open;
        self
    }

    /// Replace an existing stored core when opening.
    ///
    /// This matches Hypercore JS `overwrite: true`: existing authenticated storage is
    /// discarded and a fresh core is created from the supplied key/manifest/key pair.
    pub fn overwrite(mut self, overwrite: bool) -> Self {
        self.options.overwrite = overwrite;
        self
    }

    /// Permit a requested key mismatch to replace the stored core.
    ///
    /// Hypercore JS `force: true` only promotes a key mismatch into overwrite; matching
    /// keys and calls without an explicit key keep the existing storage intact.
    pub fn force(mut self, force: bool) -> Self {
        self.options.force = force;
        self
    }

    /// Set node cache options.
    #[cfg(feature = "cache")]
    pub fn node_cache_options(mut self, builder: CacheOptionsBuilder) -> Self {
        self.options.node_cache_options = Some(builder.build());
        self
    }

    /// Resolve asynchronous constructor overrides immediately before opening storage.
    ///
    /// This is the infallible Rust-native equivalent of Hypercore JS `options.preload`:
    /// the callback receives the complete builder, may await arbitrary work, and returns
    /// the final builder whose options are used for the one actual open/create. Use
    /// [`HypercoreBuilder::try_build_with_preload`] when preload itself may reject.
    #[instrument(err, skip_all)]
    pub async fn build_with_preload<F, Fut>(self, preload: F) -> Result<Hypercore, HypercoreError>
    where
        F: FnOnce(Self) -> Fut,
        Fut: Future<Output = Self>,
    {
        preload(self).await.build().await
    }

    /// Resolve fallible asynchronous constructor overrides before opening storage.
    ///
    /// Hypercore JS awaits `opts.preload` before `initOnce()` creates/opens the Core;
    /// a rejected preload therefore aborts construction without running `preopen` or
    /// touching Core storage. This variant preserves that rejection boundary while
    /// still allowing the preload result to replace any exposed builder option.
    #[instrument(err, skip_all)]
    pub async fn try_build_with_preload<F, Fut>(
        self,
        preload: F,
    ) -> Result<Hypercore, HypercoreError>
    where
        F: FnOnce(Self) -> Fut,
        Fut: Future<Output = Result<Self, HypercoreError>>,
    {
        preload(self).await?.build().await
    }

    /// Open or create the Hypercore.
    #[instrument(err, skip_all)]
    pub async fn build(self) -> Result<Hypercore, HypercoreError> {
        // Corestore adds several migration/materialization branches to open.
        // Boxing that state machine keeps the public builder future small on
        // standard-size executor threads.
        Box::pin(Hypercore::new(self.storage, self.options)).await
    }
}

#[cfg(test)]
mod preload_tests {
    use super::*;
    use crate::generate_signing_key;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    #[cfg(feature = "shared-core")]
    #[async_std::test]
    async fn weak_root_defaults_inactive_and_does_not_keep_shared_core_alive() {
        let raw = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .weak(true)
            .build()
            .await
            .unwrap();
        assert!(raw.weak());
        assert!(!raw.active());

        let shared = crate::replication::SharedCore::from_hypercore(raw);
        assert!(shared.weak());
        assert!(!shared.active());
        assert_eq!(shared.active_sessions(), 0);
        assert_eq!(shared.replication_active_sessions(), 0);
    }

    #[cfg(feature = "shared-core")]
    #[async_std::test]
    async fn weak_root_explicit_active_override_matches_javascript() {
        let raw = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .weak(true)
            .active(true)
            .build()
            .await
            .unwrap();
        assert!(raw.weak());
        assert!(raw.active());

        let shared = crate::replication::SharedCore::from_hypercore(raw);
        assert!(shared.weak());
        assert!(shared.active());
        assert_eq!(shared.active_sessions(), 0);
        assert_eq!(shared.replication_active_sessions(), 1);
    }

    #[async_std::test]
    async fn preopen_barrier_runs_before_open_completes() {
        let seen = Arc::new(AtomicBool::new(false));
        let marker = seen.clone();
        let storage = Storage::new_memory().await.unwrap();

        let core = HypercoreBuilder::new(storage)
            .preopen(async move {
                marker.store(true, Ordering::Release);
                Ok(())
            })
            .build()
            .await
            .unwrap();

        assert!(seen.load(Ordering::Acquire));
        assert_eq!(core.length(), 0);
    }

    #[async_std::test]
    async fn preopen_rejection_aborts_open() {
        let storage = Storage::new_memory().await.unwrap();
        let error = HypercoreBuilder::new(storage)
            .preopen(async {
                Err(HypercoreError::BadArgument {
                    context: "preopen rejected".into(),
                })
            })
            .build()
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            HypercoreError::BadArgument { ref context } if context == "preopen rejected"
        ));
    }

    #[cfg(feature = "shared-core")]
    #[async_std::test]
    async fn ongc_fires_for_raw_builder_core_close() {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let called = count.clone();
        let storage = Storage::new_memory().await.unwrap();
        let mut core = HypercoreBuilder::new(storage)
            .ongc(move || {
                called.fetch_add(1, Ordering::AcqRel);
            })
            .build()
            .await
            .unwrap();

        core.close().await.unwrap();
        core.close().await.unwrap();
        assert_eq!(count.load(Ordering::Acquire), 1);
    }

    #[async_std::test]
    async fn global_cache_is_opaque_and_disappears_after_close() {
        let storage = Storage::new_memory().await.unwrap();
        let mut core = HypercoreBuilder::new(storage)
            .global_cache(String::from("cache"))
            .build()
            .await
            .unwrap();

        assert_eq!(
            core.global_cache()
                .and_then(|cache| cache.downcast_ref::<String>())
                .map(String::as_str),
            Some("cache")
        );
        core.close().await.unwrap();
        assert!(core.global_cache().is_none());
    }

    #[async_std::test]
    async fn preload_can_install_keypair_before_open_like_javascript() {
        let signing_key = generate_signing_key();
        let public = signing_key.verifying_key();
        let key = public.to_bytes();
        let pair = PartialKeypair {
            public,
            secret: Some(signing_key),
        };
        let storage = Storage::new_memory().await.unwrap();

        let core = HypercoreBuilder::new(storage)
            .key(key)
            .build_with_preload(move |builder| {
                let pair = pair.clone();
                async move { builder.key_pair(pair) }
            })
            .await
            .unwrap();

        assert!(core.writable());
        assert_eq!(core.key(), &key);
    }
    #[async_std::test]
    async fn fallible_preload_rejection_aborts_before_preopen() {
        let preopen_ran = Arc::new(AtomicBool::new(false));
        let marker = Arc::clone(&preopen_ran);
        let storage = Storage::new_memory().await.unwrap();

        let result = HypercoreBuilder::new(storage)
            .preopen(async move {
                marker.store(true, Ordering::Release);
                Ok(())
            })
            .try_build_with_preload(|_builder| async move {
                Err(HypercoreError::InvalidOperation {
                    context: "preload rejected".into(),
                })
            })
            .await;

        assert!(matches!(
            result,
            Err(HypercoreError::InvalidOperation { ref context }) if context == "preload rejected"
        ));
        assert!(!preopen_ran.load(Ordering::Acquire));
    }
}
