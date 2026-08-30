//! High-level Corestore factory compatible with the current Holepunch Corestore model.

use async_lock::Mutex;
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex as StdMutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use crate::{
    HypercoreBuilder, HypercoreError, PartialKeypair, Storage, discovery_key,
    replication::{FindingPeers, SessionOptions, SharedCore},
    storage::{CorestoreHandle, derive_corestore_namespace},
};

const DEFAULT_NAMESPACE: [u8; 32] = [0; 32];

/// Options forwarded by [`Corestore::get`] when opening a Hypercore.
#[derive(Debug, Clone)]
pub struct CorestoreGetOptions {
    /// Deterministic Corestore name. Named cores are derived from the store primary key.
    pub name: Option<String>,
    /// Explicit Hypercore key.
    pub key: Option<[u8; 32]>,
    /// Existing Corestore discovery key. Without a public key this is open-only,
    /// matching Corestore JS's `discoveryKey` preload path.
    pub discovery_key: Option<[u8; 32]>,
    /// Explicit signing keypair. A named core derives this automatically when omitted.
    pub key_pair: Option<PartialKeypair>,
    /// Override Hypercore writability.
    pub writable: Option<bool>,
    /// Override missing-data wait behavior.
    pub wait: Option<bool>,
    /// Override missing-data timeout in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Override initial replication activity.
    pub active: Option<bool>,
    /// Persistent Corestore group topic.
    pub group: Option<[u8; 32]>,
    /// Require the core to exist already.
    pub create_if_missing: bool,
}

impl Default for CorestoreGetOptions {
    fn default() -> Self {
        Self {
            name: None,
            key: None,
            discovery_key: None,
            key_pair: None,
            writable: None,
            wait: None,
            timeout_ms: None,
            active: None,
            group: None,
            create_if_missing: true,
        }
    }
}

#[derive(Debug, Default)]
struct CorestoreRegistry {
    roots: HashMap<[u8; 32], SharedCore>,
}

#[derive(Debug, Default)]
struct CorestoreSessionRegistry {
    handles: Vec<SharedCore>,
    finding: HashMap<u64, Vec<FindingPeers>>,
}

#[derive(Debug)]
struct CorestoreInner {
    storage: CorestoreHandle,
    registry: StdMutex<CorestoreRegistry>,
    opening: Mutex<()>,
    closed: AtomicBool,
}

/// High-level Corestore factory and session.
///
/// The root owns one persistent Corestore database. [`Corestore::session`] and
/// [`Corestore::namespace`] create lightweight sessions sharing that database.
/// Repeated `get` calls reuse one underlying [`SharedCore`] and return ordinary
/// Hypercore sessions, matching Corestore JS resource sharing semantics.
#[derive(Debug)]
pub struct Corestore {
    inner: Arc<CorestoreInner>,
    namespace: [u8; 32],
    session_registry: Arc<StdMutex<CorestoreSessionRegistry>>,
    next_finding: AtomicU64,
    closed: Arc<AtomicBool>,
    root_session: bool,
}

impl Corestore {
    /// Open a Corestore database and ensure its persistent primary key exists.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, HypercoreError> {
        let storage = CorestoreHandle::open(path)?;
        storage.primary_key()?;
        Ok(Self {
            inner: Arc::new(CorestoreInner {
                storage,
                registry: StdMutex::new(CorestoreRegistry::default()),
                opening: Mutex::new(()),
                closed: AtomicBool::new(false),
            }),
            namespace: DEFAULT_NAMESPACE,
            session_registry: Arc::new(StdMutex::new(CorestoreSessionRegistry::default())),
            next_finding: AtomicU64::new(1),
            closed: Arc::new(AtomicBool::new(false)),
            root_session: true,
        })
    }

    /// Return the current 32-byte namespace.
    pub fn namespace_key(&self) -> [u8; 32] {
        self.namespace
    }

    /// Create a new Corestore session in the same namespace.
    pub fn session(&self) -> Result<Self, HypercoreError> {
        self.ensure_open()?;
        Ok(Self {
            inner: self.inner.clone(),
            namespace: self.namespace,
            session_registry: Arc::new(StdMutex::new(CorestoreSessionRegistry::default())),
            next_finding: AtomicU64::new(1),
            closed: Arc::new(AtomicBool::new(false)),
            root_session: false,
        })
    }

    /// Create a namespaced Corestore session using Corestore JS's Blake2b derivation.
    pub fn namespace(&self, name: impl AsRef<[u8]>) -> Result<Self, HypercoreError> {
        self.ensure_open()?;
        Ok(Self {
            inner: self.inner.clone(),
            namespace: derive_corestore_namespace(self.namespace, name)?,
            session_registry: Arc::new(StdMutex::new(CorestoreSessionRegistry::default())),
            next_finding: AtomicU64::new(1),
            closed: Arc::new(AtomicBool::new(false)),
            root_session: false,
        })
    }

    /// Derive the deterministic named-core keypair for this namespace.
    pub fn create_key_pair(&self, name: impl AsRef<[u8]>) -> Result<PartialKeypair, HypercoreError> {
        self.ensure_open()?;
        self.inner.storage.create_key_pair(self.namespace, name)
    }

    /// List every core stored in the shared Corestore.
    ///
    /// This matches Corestore JS `store.list()` with no namespace argument.
    pub fn list(&self) -> Result<Vec<[u8; 32]>, HypercoreError> {
        self.ensure_open()?;
        self.inner.storage.discovery_keys()
    }

    /// List named cores for an explicit Corestore namespace.
    pub fn list_namespace(&self, namespace: [u8; 32]) -> Result<Vec<[u8; 32]>, HypercoreError> {
        self.ensure_open()?;
        self.inner.storage.list_namespace(namespace)
    }

    /// Rust convenience for `list_namespace(self.namespace_key())`.
    pub fn list_current_namespace(&self) -> Result<Vec<[u8; 32]>, HypercoreError> {
        self.list_namespace(self.namespace)
    }

    /// Open a named core using deterministic Corestore key derivation.
    pub async fn get_by_name(&self, name: impl Into<String>) -> Result<SharedCore, HypercoreError> {
        self.get(CorestoreGetOptions {
            name: Some(name.into()),
            ..CorestoreGetOptions::default()
        })
        .await
    }

    /// Open a core by its public Hypercore key.
    pub async fn get_by_key(&self, key: [u8; 32]) -> Result<SharedCore, HypercoreError> {
        self.get(CorestoreGetOptions {
            key: Some(key),
            ..CorestoreGetOptions::default()
        })
        .await
    }

    /// Reopen a core by its Corestore discovery key.
    pub async fn get_by_discovery_key(
        &self,
        discovery_key: [u8; 32],
    ) -> Result<SharedCore, HypercoreError> {
        self.get(CorestoreGetOptions {
            discovery_key: Some(discovery_key),
            create_if_missing: false,
            ..CorestoreGetOptions::default()
        })
        .await
    }

    /// Open or create a Hypercore managed by this store.
    pub async fn get(&self, mut options: CorestoreGetOptions) -> Result<SharedCore, HypercoreError> {
        self.ensure_open()?;
        let selectors = usize::from(options.name.is_some())
            + usize::from(options.key.is_some())
            + usize::from(options.discovery_key.is_some());
        if selectors > 1 {
            return Err(HypercoreError::BadArgument {
                context: "Corestore get accepts only one of name, key, or discovery key".into(),
            });
        }

        let _opening = self.inner.opening.lock().await;
        self.ensure_open()?;

        let mut selected = None;
        if let Some(name) = options.name.as_deref() {
            selected = self.inner.storage.get_alias(self.namespace, name)?;
            if selected.is_none() && !options.create_if_missing {
                return Err(HypercoreError::InvalidOperation {
                    context: format!("No Hypercore named {name:?} is stored here"),
                });
            }
            if options.key_pair.is_none() {
                options.key_pair = Some(self.inner.storage.create_key_pair(self.namespace, name)?);
            }
        } else if let Some(key) = options.key {
            let dkey = discovery_key(&key);
            if self.inner.storage.has_core(dkey, false)? {
                selected = Some(dkey);
            } else if !options.create_if_missing {
                return Err(HypercoreError::InvalidOperation {
                    context: "No Hypercore is stored here".into(),
                });
            }
        } else if let Some(dkey) = options.discovery_key {
            if !self.inner.storage.has_core(dkey, false)? {
                return Err(HypercoreError::InvalidOperation {
                    context: "No Hypercore is stored here".into(),
                });
            }
            selected = Some(dkey);
        }

        let session_options = SessionOptions {
            key_pair: options.key_pair.clone(),
            writable: options.writable,
            wait: options.wait,
            timeout_ms: options.timeout_ms,
            active: options.active,
            ..SessionOptions::default()
        };

        if let Some(dkey) = selected
            && let Some(root) = self
                .inner
                .registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .roots
                .get(&dkey)
                .cloned()
        {
            let session = root.session(session_options).await?;
            if let Some(group) = options.group {
                session.set_group(group).await?;
            }
            self.track(&session);
            return Ok(session);
        }

        let storage = Storage::new_corestore(&self.inner.storage, selected).await?;
        let mut builder = HypercoreBuilder::new(storage);
        if let Some(key) = options.key {
            builder = builder.key(key);
        }
        if let Some(key_pair) = options.key_pair {
            builder = builder.key_pair(key_pair);
        }
        if let Some(writable) = options.writable {
            builder = builder.writable(writable);
        }
        if let Some(wait) = options.wait {
            builder = builder.wait(wait);
        }
        if let Some(timeout_ms) = options.timeout_ms {
            builder = builder.timeout(timeout_ms);
        }
        if let Some(active) = options.active {
            builder = builder.active(active);
        }
        if let Some(group) = options.group {
            builder = builder.group(group);
        }
        if !options.create_if_missing {
            builder = builder.open(true);
        }

        let root = SharedCore::from_hypercore(builder.build().await?);
        let dkey = root.discovery_key().await?;
        if let Some(name) = options.name {
            let aliased = self
                .inner
                .storage
                .set_alias(self.namespace, name, dkey, false)?;
            if aliased != dkey {
                root.close().await?;
                return Err(HypercoreError::InvalidOperation {
                    context: "Corestore alias was concurrently assigned to another core".into(),
                });
            }
        }
        self.inner
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .roots
            .insert(dkey, root.clone());
        let session = root.session(session_options).await?;
        self.track(&session);
        Ok(session)
    }

    /// Mark all currently and subsequently opened cores as waiting for peer discovery.
    ///
    /// The returned RAII guard mirrors Corestore JS `findingPeers()`: dropping or
    /// calling [`CorestoreFindingPeers::done`] releases every per-core guard, while
    /// cores opened during the interval are enrolled automatically.
    pub fn finding_peers(&self) -> Result<CorestoreFindingPeers, HypercoreError> {
        self.ensure_open()?;
        let id = self.next_finding.fetch_add(1, Ordering::Relaxed);
        let mut registry = self
            .session_registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.ensure_open()?;
        let guards = registry
            .handles
            .iter()
            .map(SharedCore::finding_peers)
            .collect();
        registry.finding.insert(id, guards);
        Ok(CorestoreFindingPeers {
            registry: Arc::downgrade(&self.session_registry),
            id,
            active: true,
        })
    }

    /// Close all Hypercore sessions created from this Corestore session.
    /// Closing the root Corestore also closes its shared underlying cores.
    pub async fn close(&self) -> Result<(), HypercoreError> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        if self.root_session {
            // Reject new work from every store session before waiting for any
            // currently opening core to finish. The shared opening lock then
            // makes the root extraction below race-free.
            self.inner.closed.store(true, Ordering::Release);
        }
        let _opening = self.inner.opening.lock().await;
        let handles = {
            let mut registry = self
                .session_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            registry.finding.clear();
            std::mem::take(&mut registry.handles)
        };
        let mut first_error = None;
        for handle in handles {
            if let Err(error) = handle.close().await
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        if self.root_session {
            let roots = {
                let mut registry = self
                    .inner
                    .registry
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                std::mem::take(&mut registry.roots)
            };
            for root in roots.into_values() {
                if let Err(error) = root.close().await
                    && first_error.is_none()
                {
                    first_error = Some(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn track(&self, core: &SharedCore) {
        let mut registry = self
            .session_registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for guards in registry.finding.values_mut() {
            guards.push(core.finding_peers());
        }
        registry.handles.push(core.clone());
    }

    fn ensure_open(&self) -> Result<(), HypercoreError> {
        if self.closed.load(Ordering::Acquire) || self.inner.closed.load(Ordering::Acquire) {
            return Err(HypercoreError::SessionClosed {
                context: "Corestore is closed".into(),
            });
        }
        Ok(())
    }
}

/// RAII guard for a Corestore-wide peer-discovery interval.
#[derive(Debug)]
pub struct CorestoreFindingPeers {
    registry: Weak<StdMutex<CorestoreSessionRegistry>>,
    id: u64,
    active: bool,
}

impl CorestoreFindingPeers {
    /// End the discovery interval. Repeated calls are harmless.
    pub fn done(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let Some(registry) = self.registry.upgrade() else {
            return;
        };
        registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .finding
            .remove(&self.id);
    }
}

impl Drop for CorestoreFindingPeers {
    fn drop(&mut self) {
        self.done();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn named_cores_are_stable_and_shared_across_store_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let first = store.get_by_name("main").await.unwrap();
        let first_key = first.key().await.unwrap();
        first.append(b"one").await.unwrap();

        let sibling_store = store.session().unwrap();
        let second = sibling_store.get_by_name("main").await.unwrap();
        assert_eq!(second.key().await.unwrap(), first_key);
        assert_eq!(second.length().await.unwrap(), 1);
        assert_eq!(second.get(0).await.unwrap(), Some(b"one".to_vec()));

        sibling_store.close().await.unwrap();
        assert_eq!(first.length().await.unwrap(), 1);
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn namespaces_derive_distinct_named_cores_and_list_like_js() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let app = store.namespace("app").unwrap();
        let nested = app.namespace("nested").unwrap();

        let root_core = store.get_by_name("main").await.unwrap();
        let app_core = app.get_by_name("main").await.unwrap();
        let nested_core = nested.get_by_name("main").await.unwrap();
        let root_key = root_core.key().await.unwrap();
        let app_key = app_core.key().await.unwrap();
        let nested_key = nested_core.key().await.unwrap();
        assert_ne!(root_key, app_key);
        assert_ne!(app_key, nested_key);
        assert_ne!(root_key, nested_key);

        let all = store.list().unwrap();
        assert_eq!(all.len(), 3);
        assert!(all.contains(&root_core.discovery_key().await.unwrap()));
        assert!(all.contains(&app_core.discovery_key().await.unwrap()));
        assert!(all.contains(&nested_core.discovery_key().await.unwrap()));
        assert_eq!(
            app.list_current_namespace().unwrap(),
            vec![app_core.discovery_key().await.unwrap()]
        );

        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn finding_peers_tracks_only_sessions_from_the_calling_store() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let mut finding = store.finding_peers().unwrap();
        assert_eq!(
            store
                .session_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .finding[&finding.id]
                .len(),
            0
        );

        let _root_core = store.get_by_name("root").await.unwrap();
        assert_eq!(
            store
                .session_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .finding[&finding.id]
                .len(),
            1
        );

        let sibling = store.session().unwrap();
        let _sibling_core = sibling.get_by_name("sibling").await.unwrap();
        assert_eq!(
            store
                .session_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .finding[&finding.id]
                .len(),
            1,
            "Corestore JS findingPeers is scoped to one Corestore session"
        );

        finding.done();
        assert!(
            store
                .session_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .finding
                .is_empty()
        );
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn require_existing_rejects_missing_named_and_keyed_cores() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();

        let named = store
            .get(CorestoreGetOptions {
                name: Some("missing".into()),
                create_if_missing: false,
                ..CorestoreGetOptions::default()
            })
            .await;
        assert!(matches!(named, Err(HypercoreError::InvalidOperation { .. })));

        let keyed = store
            .get(CorestoreGetOptions {
                key: Some([7; 32]),
                create_if_missing: false,
                ..CorestoreGetOptions::default()
            })
            .await;
        assert!(matches!(keyed, Err(HypercoreError::InvalidOperation { .. })));

        let discovery = store.get_by_discovery_key([8; 32]).await;
        assert!(matches!(
            discovery,
            Err(HypercoreError::InvalidOperation { .. })
        ));
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn root_close_invalidates_store_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let store = Corestore::open(directory.path()).unwrap();
        let child = store.session().unwrap();
        let core = child.get_by_name("main").await.unwrap();
        store.close().await.unwrap();

        assert!(matches!(
            child.get_by_name("other").await,
            Err(HypercoreError::SessionClosed { .. })
        ));
        assert!(matches!(core.length().await, Err(HypercoreError::SessionClosed { .. })));
    }
}
