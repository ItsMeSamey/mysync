//! Unix native-only proof of an actual local Provider join and retained store identity.
//! No external request accepts this token or a serialized substitute for it.
use super::*;
use centeral_sdk::app_unregister::{AppRegistrationBinding, AppUnregisterClosureBasis};
use centeral_sdk::protocol::SessionOperationId;
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicU64, Ordering};

// Tokens never cross processes. This ordering excludes a successor whose State
// was loaded before the original owner actually joined.
static CONTINUITY_ORDER: AtomicU64 = AtomicU64::new(0);
fn next_order() -> Result<u64, String> {
    let mut previous = CONTINUITY_ORDER.load(Ordering::SeqCst);
    loop {
        let next = previous
            .checked_add(1)
            .ok_or_else(|| "Provider continuity ordering is exhausted".to_string())?;
        match CONTINUITY_ORDER.compare_exchange_weak(
            previous,
            next,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => return Ok(next),
            Err(observed) => previous = observed,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppUnregisterProviderIdentity {
    account_public_key: String,
    provider_instance: String,
    retirement_id: u64,
}
impl AppUnregisterProviderIdentity {
    pub fn account_public_key(&self) -> &str {
        &self.account_public_key
    }
    pub fn provider_instance(&self) -> &str {
        &self.provider_instance
    }
    pub fn retirement_id(&self) -> u64 {
        self.retirement_id
    }
}

struct StoreBinding {
    canonical_path: PathBuf,
    directory: File,
    device: u64,
    inode: u64,
}

pub(super) struct StartupStoreBinding {
    store: Arc<StoreBinding>,
    load_order: u64,
}
impl StartupStoreBinding {
    /// Internal identity comparison for account-owned stores. No ownership token
    /// or shutdown claim is created, and no path is adopted after state load.
    #[cfg(all(feature = "mesh-core", any(target_os = "linux", target_os = "android")))]
    pub(super) fn directory_identity(&self) -> Result<(u64, u64), String> {
        let held = self
            .store
            .directory
            .metadata()
            .map_err(|error| error.to_string())?;
        if !held.is_dir() || held.dev() != self.store.device || held.ino() != self.store.inode {
            return Err("retained account directory identity changed".into());
        }
        Ok((held.dev(), held.ino()))
    }
    /// Called before load_state. Failure disables only this optional proof.
    pub(super) fn capture_before_load(path: &Path) -> Result<Arc<Self>, String> {
        let load_order = next_order()?;
        std::fs::create_dir_all(path)
            .map_err(|e| format!("prepare actual Provider directory for continuity: {e}"))?;
        Ok(Arc::new(Self {
            store: Arc::new(StoreBinding::capture(path)?),
            load_order,
        }))
    }

    pub(super) fn validate_after_load(
        captured: Result<Arc<Self>, String>,
        path: &Path,
    ) -> Result<Arc<Self>, String> {
        let captured = captured?;
        if !captured.store.still_named(path)? {
            return Err("Provider store changed while loading State".into());
        }
        Ok(captured)
    }
}
impl StoreBinding {
    fn capture(path: &Path) -> Result<Self, String> {
        let canonical_path = std::fs::canonicalize(path)
            .map_err(|e| format!("resolve actual Provider store: {e}"))?;
        let before = std::fs::metadata(&canonical_path)
            .map_err(|e| format!("inspect actual Provider store: {e}"))?;
        if !before.is_dir() {
            return Err("actual Provider store is not a directory".into());
        }
        let directory = File::open(&canonical_path)
            .map_err(|e| format!("retain actual Provider store: {e}"))?;
        let held = directory
            .metadata()
            .map_err(|e| format!("inspect retained Provider store: {e}"))?;
        let after = std::fs::metadata(&canonical_path)
            .map_err(|e| format!("recheck actual Provider store: {e}"))?;
        if !held.is_dir()
            || before.dev() != held.dev()
            || before.ino() != held.ino()
            || after.dev() != held.dev()
            || after.ino() != held.ino()
            || std::fs::canonicalize(path)
                .map_err(|e| format!("recheck Provider store path: {e}"))?
                != canonical_path
        {
            return Err("actual Provider store changed during capture".into());
        }
        Ok(Self {
            canonical_path,
            device: held.dev(),
            inode: held.ino(),
            directory,
        })
    }
    fn same_directory(&self, current: &Self) -> Result<bool, String> {
        let held = self
            .directory
            .metadata()
            .map_err(|e| format!("recheck retained Provider store: {e}"))?;
        let now = current
            .directory
            .metadata()
            .map_err(|e| format!("recheck current Provider store: {e}"))?;
        Ok(held.is_dir()
            && now.is_dir()
            && held.dev() == self.device
            && held.ino() == self.inode
            && now.dev() == current.device
            && now.ino() == current.inode
            && self.device == current.device
            && self.inode == current.inode
            && self.canonical_path == current.canonical_path)
    }
    fn still_named(&self, path: &Path) -> Result<bool, String> {
        let canonical = std::fs::canonicalize(path)
            .map_err(|e| format!("recheck Provider store before commit: {e}"))?;
        let current = std::fs::metadata(&canonical)
            .map_err(|e| format!("inspect Provider store before commit: {e}"))?;
        Ok(canonical == self.canonical_path
            && current.is_dir()
            && current.dev() == self.device
            && current.ino() == self.inode)
    }
}

/// Minted only after the exact retained runtime completes its normal shutdown.
/// It proves local runtime closure, not remote TCP acknowledgement or cleanup.
/// The held ordinary directory handle prevents inode reuse while this proof lives.
pub struct JoinedAppUnregisterProvider {
    identity: AppUnregisterProviderIdentity,
    store: Arc<StoreBinding>,
    join_order: u64,
}
impl JoinedAppUnregisterProvider {
    pub fn identity(&self) -> &AppUnregisterProviderIdentity {
        &self.identity
    }
}
impl std::fmt::Debug for JoinedAppUnregisterProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JoinedAppUnregisterProvider")
            .field("identity", &self.identity)
            .field("store", &"[retained directory]")
            .finish()
    }
}

fn failure(message: impl Into<String>) -> Response {
    Response::Error {
        code: "unregister_continuity".into(),
        message: message.into(),
    }
}
fn identity(
    service: &CenteralService,
    state: &ServiceState,
    retirement_id: u64,
) -> Result<AppUnregisterProviderIdentity, String> {
    if !AppRegistrationBinding::valid_account(&state.local_public_key)
        || !SessionOperationId::valid_namespace(&service.persistent_forward_instance)
        || retirement_id == 0
    {
        return Err("actual Provider has no valid unregister identity".into());
    }
    Ok(AppUnregisterProviderIdentity {
        account_public_key: state.local_public_key.clone(),
        provider_instance: service.persistent_forward_instance.clone(),
        retirement_id,
    })
}

impl ServiceRuntime {
    /// Read the actual retained runtime identity; this alone is not a join proof.
    pub async fn app_unregister_provider_identity(
        &self,
    ) -> Result<AppUnregisterProviderIdentity, String> {
        let service = self
            .tasks
            .managed_service
            .as_ref()
            .ok_or_else(|| "runtime has no retained Provider service".to_string())?;
        let state = service.state.lock().await;
        identity(service, &state, self.retirement.id())
    }

    /// Always requests and awaits normal shutdown, even if optional proof capture fails.
    /// Every returned Err means local shutdown joined but this proof is unavailable.
    /// Cancellation does not cancel the retained retirement owner and mints no proof.
    pub async fn shutdown_for_app_unregister(self) -> Result<JoinedAppUnregisterProvider, String> {
        // Preserve shutdown's request-before-first-await behavior. The actual service
        // remains retained by these tasks while optional capture and cleanup proceed.
        let service = self.tasks.managed_service.as_ref();
        let retirement_id = self.retirement.id();
        self.retirement.request();
        let captured = async {
            let service =
                service.ok_or_else(|| "runtime has no retained Provider service".to_string())?;
            let startup = service.unregister_store.as_ref().map_err(Clone::clone)?;
            let state = service.state.lock().await;
            let identity = identity(service, &state, retirement_id)?;
            if !startup.store.still_named(&service.base_path)? {
                return Err("original Provider store changed since State was loaded".into());
            }
            Ok::<_, String>((identity, startup.store.clone()))
        }
        .await;
        self.retirement.wait_closed().await;
        captured
            .and_then(|(identity, store)| {
                let service = service.expect("successful capture retained the service");
                if !store.still_named(&service.base_path)? {
                    return Err("original Provider store changed before shutdown joined".into());
                }
                Ok(JoinedAppUnregisterProvider {
                    identity,
                    store,
                    join_order: next_order()?,
                })
            })
            .map_err(|e| {
                format!("Provider shutdown joined; unregister continuity proof unavailable: {e}")
            })
    }

    /// Trusted native management only. JSON and SDK callers cannot supply a join token.
    /// The same immutable intent may gain a durable closure basis without changing
    /// its original decision or outcome. Generic errors remain non-terminal evidence.
    pub async fn cancel_app_unregister_after_join(
        &self,
        joined: &JoinedAppUnregisterProvider,
        app_id: &str,
        operation_id: SessionOperationId,
        expected: AppRegistrationBinding,
    ) -> Response {
        if self.retirement.status() != RetirementStatus::Active {
            return failure("current Provider is retiring");
        }
        let Some(service) = self.tasks.managed_service.as_ref() else {
            return failure("runtime has no retained Provider service");
        };
        if expected.validate_for(app_id).is_err()
            || expected.account_public_key != joined.identity.account_public_key
            || expected.provider_instance != joined.identity.provider_instance
            || expected.provider_instance == service.persistent_forward_instance
        {
            return failure("joined owner does not match the original unregister intent");
        }
        let startup = match &service.unregister_store {
            Ok(startup) => startup,
            Err(error) => return failure(error.clone()),
        };
        if startup.load_order <= joined.join_order {
            return failure("replacement Provider State was loaded before the original joined");
        }
        let current_store = &startup.store;
        match joined.store.same_directory(current_store) {
            Ok(true) => {}
            Ok(false) => return failure("replacement Provider uses a different store directory"),
            Err(error) => return failure(error),
        }
        let mut state = service.state.lock().await;
        if self.retirement.status() != RetirementStatus::Active
            || state.local_public_key != joined.identity.account_public_key
        {
            return failure("current Provider owner or account changed");
        }
        match current_store.still_named(&service.base_path) {
            Ok(true) => {}
            Ok(false) => return failure("current Provider store changed before commit"),
            Err(error) => return failure(error),
        }
        let basis = AppUnregisterClosureBasis::JoinedOriginalProvider {
            provider_instance: joined.identity.provider_instance.clone(),
            retirement_id: joined.identity.retirement_id,
        };
        match service.cancel_unregister_operation_with_closure(
            &mut state,
            app_id,
            &operation_id,
            &expected,
            basis,
        ) {
            Ok(record) => Response::AppUnregisterOperation(Some(record)),
            Err(response) => *response,
        }
    }
}

#[cfg(test)]
#[path = "app_unregister_continuity_tests.rs"]
mod tests;
