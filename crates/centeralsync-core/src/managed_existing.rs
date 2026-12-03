//! Existing-bundle managed execution. The wrapper intentionally exposes neither
//! an ordinary SDK client nor the creation/discovery/sharing engine methods.
use super::*;
use crate::managed_data::{EngineDataClient, ManagedDataTransport};
use centeral_sdk::managed_sync::{
    ManagedSyncBundle, ManagedSyncMode, ManagedSyncRequestRecord, ManagedSyncStatus,
};
use std::sync::Arc;

pub(super) const OWNER: &str = "managed-owner.json";
pub(super) const CONFIG: &str = "managed-config.json";
const MAX_OWNER_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ManagedStoreBinding {
    version: u8,
    pub(super) approval: ManagedSyncRequestRecord,
    local_root: PathBuf,
    root_snapshot: RootSnapshot,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManagedConfig {
    version: u8,
    binding: ManagedStoreBinding,
    config: Config,
}

fn same_identity(a: &ManagedStoreBinding, b: &ManagedStoreBinding) -> bool {
    a.version == 1
        && b.version == 1
        && a.local_root == b.local_root
        && a.root_snapshot == b.root_snapshot
        && a.approval.app_id == b.approval.app_id
        && a.approval.operation_id == b.approval.operation_id
        && a.approval.intent == b.approval.intent
        && a.approval.attachment_id == b.approval.attachment_id
}

pub(super) fn decode_config(bytes: &[u8], expected: &ManagedStoreBinding) -> Result<Config> {
    let stored: ManagedConfig = serde_json::from_slice(bytes)?;
    if stored.version != 1 || stored.binding != *expected {
        return Err(invalid());
    }
    Ok(stored.config)
}
pub(super) fn encode_config(config: &Config, binding: &ManagedStoreBinding) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec_pretty(&ManagedConfig {
        version: 1,
        binding: binding.clone(),
        config: config.clone(),
    })?)
}

pub(super) struct ManagedRun {
    pub binding: ManagedStoreBinding,
    pub provider_instance: String,
    pub transport: Arc<dyn ManagedDataTransport>,
    root: RootProof,
}

fn invalid() -> Error {
    Error::Centeral("This managed folder's approval, Provider, resource access or saved attachment changed. Existing local data and recovery records have been kept.".into())
}

pub(super) fn mode(record: &ManagedSyncRequestRecord) -> Result<SyncMode> {
    match record.selected_mode.ok_or_else(invalid)? {
        ManagedSyncMode::SendReceive => Ok(SyncMode::SendReceive),
        ManagedSyncMode::SendOnly => Ok(SyncMode::SendOnly),
        ManagedSyncMode::ReceiveOnly => Ok(SyncMode::ReceiveOnly),
    }
}

fn validate_approval(record: &ManagedSyncRequestRecord) -> Result<()> {
    record
        .intent
        .validate_for(&record.app_id)
        .map_err(centeral_error)?;
    if record.status != ManagedSyncStatus::Approved
        || record.revision == 0
        || !record.operation_id.is_valid()
        || record
            .attachment_id
            .as_ref()
            .is_none_or(|id| !is_hex(id, 32))
    {
        return Err(invalid());
    }
    mode(record)?;
    Ok(())
}

impl ManagedRun {
    pub(super) fn root_directory(&self) -> Result<Dir> {
        self.root.try_clone_directory()
    }
    pub(super) async fn check(&self) -> Result<()> {
        let fresh = self.transport.bundle().await.map_err(centeral_error)?;
        self.validate_bundle(&fresh)?;
        self.root.verify_snapshot(&self.binding.root_snapshot)
    }
    fn validate_bundle(&self, fresh: &ManagedSyncBundle) -> Result<()> {
        if fresh.approval != self.binding.approval
            || fresh.provider_instance != self.provider_instance
        {
            return Err(invalid());
        }
        let expected = &self.binding.approval.intent.expected_bundle;
        if fresh.resources.len() != 3
            || fresh.access.len() != 3
            || expected
                .iter()
                .any(|record| fresh.resources.iter().filter(|got| *got == record).count() != 1)
        {
            return Err(invalid());
        }
        let mode = mode(&self.binding.approval)?;
        for resource in expected {
            let matches = fresh
                .access
                .iter()
                .filter(|access| {
                    access.key == resource.key && access.public_key == resource.public_key
                })
                .collect::<Vec<_>>();
            if matches.len() != 1
                || !matches[0].can_read
                || (mode.publishes() && !matches[0].can_write)
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
    fn validate_set(&self, set: &SyncSet) -> Result<()> {
        validate_bound_set(&self.binding, set)
    }
}

pub(super) fn check_store(root: &Dir, expected: Option<&ManagedStoreBinding>) -> Result<()> {
    let observed = storage::read_optional_bounded(root, OWNER, MAX_OWNER_BYTES)?;
    match (expected, observed) {
        (None, None) => {
            if storage::read_optional(root, CONFIG)?.is_some() {
                return Err(invalid());
            }
            Ok(())
        }
        (Some(expected), Some((bytes, _))) => {
            let observed: ManagedStoreBinding =
                serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            if !same_identity(&observed, expected) {
                return Err(invalid());
            }
            Ok(())
        }
        _ => Err(invalid()),
    }
}

/// Own one approved existing attachment. The caller owns and drains the actual
/// operation future before completing pause/stop/logout. Dropping a future is
/// not proof of remote or local cleanup. This object does not own the Provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManagedLocalClosure {
    Settled,
    RecoveryPending,
}

pub struct ManagedExistingEngine {
    engine: SyncEngine,
    run: Arc<ManagedRun>,
}

impl ManagedExistingEngine {
    /// Opens a generated, dedicated managed store and a user-selected existing
    /// root. Known-root reservation and explicit user approval belong to the
    /// trusted scheduler; this does not discover another app's private stores.
    pub async fn open(
        config_dir: PathBuf,
        local_root: PathBuf,
        approval: ManagedSyncRequestRecord,
        provider_instance: String,
        transport: Arc<dyn ManagedDataTransport>,
    ) -> Result<Self> {
        validate_approval(&approval)?;
        if !is_hex(&provider_instance, 32) {
            return Err(invalid());
        }
        let application =
            ApplicationScope::new(approval.app_id.clone(), "Managed application folder")?;
        let local_root = std::path::absolute(local_root)?;
        let selected = RootProof::open_existing(&local_root)?;
        let binding = ManagedStoreBinding {
            version: 1,
            approval,
            local_root,
            root_snapshot: selected.snapshot().clone(),
        };
        let run = Arc::new(ManagedRun {
            binding: binding.clone(),
            provider_instance,
            transport,
            root: selected,
        });
        run.check().await?;
        let created_store = storage::directory(&config_dir, true)?;
        let config_path = std::path::absolute(&config_dir)?;
        let config_proof = RootProof::open_existing(&config_path)?;
        let config_root = config_proof.try_clone_directory()?;
        drop(created_store);
        if run.root.overlaps(&config_proof)? {
            return Err(invalid());
        }
        let _lock = storage::lock(&config_root)?;
        if storage::read_optional(&config_root, "config.json")?.is_some() {
            return Err(invalid());
        }
        let marker = storage::read_optional_bounded(&config_root, OWNER, MAX_OWNER_BYTES)?;
        if marker.is_none() {
            for entry in config_root.entries()? {
                if entry?.file_name() != "operation.lock" {
                    return Err(invalid());
                }
            }
            let bytes = serde_json::to_vec(&binding)?;
            if bytes.len() > MAX_OWNER_BYTES {
                return Err(invalid());
            }
            storage::atomic_write(&config_root, OWNER, &bytes)?;
        } else {
            check_store(&config_root, Some(&binding))?;
        }
        let bytes = storage::read_optional(&config_root, CONFIG)?;
        let new_store = bytes.is_none();
        if new_store {
            for entry in config_root.entries()? {
                let name = entry?.file_name();
                if name != "operation.lock"
                    && name != OWNER
                    && name != application_scope::OWNER_FILE
                {
                    return Err(invalid());
                }
            }
            let app_marker = serde_json::to_vec(
                &serde_json::json!({"version":1,"app_id":application.app_id()}),
            )?;
            if storage::read_optional(&config_root, application_scope::OWNER_FILE)?.is_some() {
                application_scope::check_marker(&config_root, Some(&application))?;
            } else {
                storage::atomic_write(&config_root, application_scope::OWNER_FILE, &app_marker)?;
            }
        }
        let config = match bytes {
            Some(bytes) => decode_config(&bytes, &binding)?,
            None => Config {
                device_id: hex::encode(rand::random::<[u8; 16]>()),
                sets: vec![SyncSet {
                    id: binding.approval.intent.descriptor.set_id().into(),
                    name: fallback_name(&binding.approval.intent.suggested_name),
                    local_root: binding.local_root.clone(),
                    account_id: Some(binding.approval.intent.expected_account.clone()),
                    group_ids: Vec::new(),
                    enabled: true,
                    mode: mode(&binding.approval)?,
                    resource_creation_pending: false,
                    last_sync_ms: None,
                    preserved_copies: Vec::new(),
                }],
                sets_version: 2,
                app_id: Some(application.app_id().into()),
            },
        };
        validate_config(&config)?;
        application_scope::check_marker(&config_root, Some(&application))?;
        application_scope::check_config(&config, Some(&application))?;
        if config.sets.len() != 1 {
            return Err(invalid());
        }
        run.validate_set(&config.sets[0])?;
        let mut engine = SyncEngine {
            attachment_roots: storage::DirectoryOpen::Create,
            native_session: None,
            application: Some(application),
            managed_binding: Some(binding),
            config_root,
            config_path,
            config,
            endpoint_path: None,
            provider_endpoint: None,
        };
        let root = run.root_directory()?;
        engine.check_private_storage_overlap(&engine.config.sets[0].local_root, &root)?;
        if new_store {
            engine.persist_config()?;
        }
        engine.reload_config()?;
        #[cfg(unix)]
        storage::sync_directory(&engine.config_root)?;
        Ok(Self { engine, run })
    }
    /// Explicitly replace only the approval revision/direction after the trusted
    /// scheduler has drained every previous cycle. No resources or grants are
    /// created. An exact retry may finish an uncertain atomic publication.
    pub async fn rebind_saved(
        config_dir: PathBuf,
        local_root: PathBuf,
        expected_previous: ManagedSyncRequestRecord,
        approval: ManagedSyncRequestRecord,
        provider_instance: String,
        transport: Arc<dyn ManagedDataTransport>,
    ) -> Result<Self> {
        validate_approval(&expected_previous)?;
        validate_approval(&approval)?;
        if !is_hex(&provider_instance, 32) || approval.revision <= expected_previous.revision {
            return Err(invalid());
        }
        let root = RootProof::open_existing(&local_root)?;
        let local_root = root.selected_path().to_path_buf();
        let next = ManagedStoreBinding {
            version: 1,
            approval: approval.clone(),
            local_root: local_root.clone(),
            root_snapshot: root.snapshot().clone(),
        };
        let previous = ManagedStoreBinding {
            approval: expected_previous,
            ..next.clone()
        };
        if !same_identity(&previous, &next) {
            return Err(invalid());
        }
        let run = ManagedRun {
            binding: next.clone(),
            provider_instance: provider_instance.clone(),
            transport: transport.clone(),
            root,
        };
        run.check().await?;
        {
            let store_proof = RootProof::open_existing(&config_dir)?;
            if run.root.overlaps(&store_proof)? {
                return Err(invalid());
            }
            let store = store_proof.try_clone_directory()?;
            let _lock = storage::lock(&store)?;
            check_store(&store, Some(&next))?;
            let bytes = storage::read_optional(&store, CONFIG)?.ok_or_else(invalid)?;
            let saved: ManagedConfig = serde_json::from_slice(&bytes)?;
            if saved.version != 1 {
                return Err(invalid());
            }
            if saved.binding == next {
                // Same-target retry: verify actual bytes and retained data before
                // completing the original uncertain publication.
                if saved.config.sets.len() != 1 {
                    return Err(invalid());
                }
                run.validate_set(&saved.config.sets[0])?;
                #[cfg(unix)]
                storage::sync_directory(&store)?;
            } else {
                if saved.binding != previous || saved.config.sets.len() != 1 {
                    return Err(invalid());
                }
                let mut config = saved.config;
                validate_config(&config)?;
                let application =
                    ApplicationScope::new(approval.app_id.clone(), "Managed application folder")?;
                application_scope::check_marker(&store, Some(&application))?;
                application_scope::check_config(&config, Some(&application))?;
                let old = &config.sets[0];
                if old.id != previous.approval.intent.descriptor.set_id()
                    || old.mode != mode(&previous.approval)?
                    || old.local_root != previous.local_root
                    || old.account_id.as_deref()
                        != Some(previous.approval.intent.expected_account.as_str())
                    || !old.group_ids.is_empty()
                    || old.resource_creation_pending
                    || !old.enabled
                {
                    return Err(invalid());
                }
                // Do not clear/complete pending recovery to make a mode change fit.
                if old.mode != mode(&next.approval)? {
                    use cap_fs_ext::DirExt;
                    match store.open_dir_nofollow("state") {
                        Ok(state) => {
                            if recase::Journal::load(&state, &format!("recase-{}.json", old.id))?
                                .is_some()
                            {
                                return Err(invalid());
                            }
                            let baseline = match storage::read_optional(
                                &state,
                                &format!("{}.json", old.id),
                            )? {
                                Some(bytes) => serde_json::from_slice(&bytes)?,
                                None => Manifest::default(),
                            };
                            validate_manifest(&baseline)?;
                            let directory = run.root_directory()?;
                            applied::validate_mode_change(&state, &old.id, &directory, &baseline)?;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                run.root.verify_snapshot(&next.root_snapshot)?;
                store_proof.verify_current()?;
                config.sets[0].mode = mode(&next.approval)?;
                storage::atomic_write(&store, CONFIG, &encode_config(&config, &next)?)?;
            }
        }
        Self::open(
            config_dir,
            local_root,
            approval,
            provider_instance,
            transport,
        )
        .await
    }

    /// Inspect completed local work without starting recovery or contacting the
    /// Provider. Call only after the actual sync future has returned. A retained
    /// observation journal without a pending mutation is settled, not discarded.
    pub fn local_closure_status(&self) -> Result<ManagedLocalClosure> {
        inspect_local_closure(&self.engine, &self.run.binding, &self.run.root_directory()?)
    }

    pub fn approval(&self) -> &ManagedSyncRequestRecord {
        &self.run.binding.approval
    }

    pub fn attachment(&self) -> &SyncSet {
        &self.engine.config.sets[0]
    }
    /// Same retained managed lease and data contract; optional completion is
    /// returned only after core finalization. It grants no report authority.
    pub async fn sync_expected_completion(
        &mut self,
        expected: &SyncSet,
    ) -> Result<crate::SyncRunResult> {
        self.run.validate_set(expected)?;
        self.run.check().await?;
        self.engine
            .sync_inner_observed_completion(
                &expected.id,
                Some(expected),
                Some(self.run.clone()),
                None,
                true,
            )
            .await
    }

    pub async fn sync_expected(&mut self, expected: &SyncSet) -> Result<SyncReport> {
        self.run.validate_set(expected)?;
        self.run.check().await?;
        self.engine
            .sync_inner_with_managed(&expected.id, Some(expected), Some(self.run.clone()))
            .await
    }
}

pub(super) async fn client_for(run: Arc<ManagedRun>, set: &SyncSet) -> Result<EngineDataClient> {
    run.validate_set(set)?;
    run.check().await?;
    Ok(EngineDataClient::Managed { run })
}

pub(super) fn inspect_local_closure(
    engine: &SyncEngine,
    binding: &ManagedStoreBinding,
    root: &Dir,
) -> Result<ManagedLocalClosure> {
    use cap_fs_ext::DirExt;
    let _lock = storage::lock(&engine.config_root)?;
    engine.check_application_store()?;
    let bytes = storage::read_optional(&engine.config_root, CONFIG)?.ok_or_else(invalid)?;
    let config = decode_config(&bytes, binding)?;
    if config.sets.len() != 1 {
        return Err(invalid());
    }
    validate_bound_set(binding, &config.sets[0])?;
    let state = match engine.config_root.open_dir_nofollow("state") {
        Ok(state) => state,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ManagedLocalClosure::Settled);
        }
        Err(error) => return Err(error.into()),
    };
    let id = &config.sets[0].id;
    if recase::Journal::load(&state, &format!("recase-{id}.json"))?.is_some()
        || applied::has_pending(&state, id)?
    {
        return Ok(ManagedLocalClosure::RecoveryPending);
    }
    let baseline = match storage::read_optional(&state, &format!("{id}.json"))? {
        Some(bytes) => serde_json::from_slice(&bytes)?,
        None => Manifest::default(),
    };
    validate_manifest(&baseline)?;
    applied::validate_mode_change(&state, id, root, &baseline)?;
    Ok(ManagedLocalClosure::Settled)
}

fn validate_bound_set(binding: &ManagedStoreBinding, set: &SyncSet) -> Result<()> {
    let record = &binding.approval;
    if set.id != record.intent.descriptor.set_id()
        || set.account_id.as_deref() != Some(record.intent.expected_account.as_str())
        || set.local_root != binding.local_root
        || set.mode != mode(record)?
        || !set.group_ids.is_empty()
        || set.resource_creation_pending
        || !set.enabled
    {
        return Err(invalid());
    }
    Ok(())
}

#[path = "managed_recovery.rs"]
mod recovery;
pub use recovery::{ManagedRecoveryAuthority, ManagedRecoveryBinding, ManagedRecoveryResult};
