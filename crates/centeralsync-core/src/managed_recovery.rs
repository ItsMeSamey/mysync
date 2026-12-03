//! Local repair of already recorded mutations under an exclusive runtime receipt.
//! No data client, remote writes, resource creation, scans or new sync plan exist
//! on this path. The native adapter retains the actual exclusive recovery owner.
use super::*;
use cap_fs_ext::DirExt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedRecoveryBinding {
    pub approval: ManagedSyncRequestRecord,
    pub provider_instance: String,
}

/// Implement only as an adapter over the trusted runtime's exclusive recovery
/// capability. This returned snapshot is comparison data, not authority itself.
/// Validation must check that capability's current ownership synchronously.
pub trait ManagedRecoveryAuthority {
    fn validate(&self) -> centeral_sdk::Result<ManagedRecoveryBinding>;
}

fn check_authority(
    authority: &dyn ManagedRecoveryAuthority,
    approval: &ManagedSyncRequestRecord,
    instance: &str,
) -> Result<()> {
    if !is_hex(instance, 32) {
        return Err(invalid());
    }
    let current = authority.validate().map_err(centeral_error)?;
    if current.approval != *approval || current.provider_instance != instance {
        return Err(invalid());
    }
    Ok(())
}

fn recover_recorded(
    engine: &mut SyncEngine,
    binding: &ManagedStoreBinding,
    root: &Dir,
) -> Result<ManagedLocalClosure> {
    {
        let _lock = storage::lock(&engine.config_root)?;
        engine.check_application_store()?;
        let projected = engine.reload_config()?;
        if engine.config.sets.len() != 1 {
            return Err(invalid());
        }
        validate_bound_set(binding, &engine.config.sets[0])?;
        // A never-run store has nothing to recover; do not create metadata to
        // manufacture a cleanup receipt.
        match engine.config_root.open_dir_nofollow("state") {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ManagedLocalClosure::Settled);
            }
            Err(error) => return Err(error.into()),
        }
        let id = engine.config.sets[0].id.clone();
        engine.recover_directory_recase(0, Some(root))?;
        let base = engine.load_manifest(&id)?;
        let mut progress = applied::Progress::open(&engine.state_dir()?, &id, root, &base)?;
        if let Err(error) = progress.recover(root) {
            return Err(engine.record_preservation_error(0, error));
        }
        let mut changed = projected;
        let mut known = engine.config.sets[0]
            .preserved_copies
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>();
        for location in progress.preserved() {
            if known.insert(location.clone()) {
                engine.config.sets[0].preserved_copies.push(location);
                changed = true;
            }
        }
        if changed {
            engine.persist_config()?;
        }
        // Drop the actual journal handle before the final independent inspection.
        // No Finish/clear/new manifest is invented for an interrupted sync cycle.
        drop(progress);
    }
    inspect_local_closure(engine, binding, root)
}

impl ManagedExistingEngine {
    /// Complete only the existing local recovery journal after the scheduler has
    /// drained the original sync future and acquired an exclusive recovery token.
    /// The caller finishes that token only after this returns Settled.
    pub fn recover_local(
        &mut self,
        authority: &dyn ManagedRecoveryAuthority,
    ) -> Result<ManagedLocalClosure> {
        check_authority(
            authority,
            &self.run.binding.approval,
            &self.run.provider_instance,
        )?;
        let root = self.run.root_directory()?;
        recover_recorded(&mut self.engine, &self.run.binding, &root)
    }

    /// Reopen retained local debt after a runtime restart without constructing a
    /// normal data transport or requiring the stopped attachment to be Approved.
    /// The exact old approved record is loaded from the caller's durable record;
    /// the exclusive runtime receipt validates it against the current Provider.
    pub fn recover_saved_local(
        config_dir: PathBuf,
        local_root: PathBuf,
        expected_approval: ManagedSyncRequestRecord,
        current_provider_instance: &str,
        authority: &dyn ManagedRecoveryAuthority,
    ) -> Result<ManagedLocalClosure> {
        recover_saved_binding(
            config_dir,
            local_root,
            &expected_approval,
            None,
            current_provider_instance,
            authority,
        )
        .map(|result| result.closure)
    }

    /// Reconcile the exact old/new envelope after an interrupted explicit rebind.
    /// The new cycle's exclusive token authorizes cleanup only. The actual saved
    /// revision/direction is returned unchanged; this never completes the rebind.
    pub fn recover_rebind_local(
        config_dir: PathBuf,
        local_root: PathBuf,
        expected_previous: ManagedSyncRequestRecord,
        expected_next: ManagedSyncRequestRecord,
        current_provider_instance: &str,
        authority: &dyn ManagedRecoveryAuthority,
    ) -> Result<ManagedRecoveryResult> {
        if expected_next.revision <= expected_previous.revision {
            return Err(invalid());
        }
        recover_saved_binding(
            config_dir,
            local_root,
            &expected_next,
            Some(&expected_previous),
            current_provider_instance,
            authority,
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedRecoveryResult {
    pub closure: ManagedLocalClosure,
    pub saved_approval: ManagedSyncRequestRecord,
}

fn recover_saved_binding(
    config_dir: PathBuf,
    local_root: PathBuf,
    authorized: &ManagedSyncRequestRecord,
    previous: Option<&ManagedSyncRequestRecord>,
    current_provider_instance: &str,
    authority: &dyn ManagedRecoveryAuthority,
) -> Result<ManagedRecoveryResult> {
    validate_approval(authorized)?;
    if let Some(previous) = previous {
        validate_approval(previous)?;
    }
    check_authority(authority, authorized, current_provider_instance)?;
    let selected = RootProof::open_existing(&local_root)?;
    let store = RootProof::open_existing(&config_dir)?;
    if selected.overlaps(&store)? {
        return Err(invalid());
    }
    let config_root = store.try_clone_directory()?;
    let root = selected.try_clone_directory()?;
    let expected = ManagedStoreBinding {
        version: 1,
        approval: authorized.clone(),
        local_root: selected.selected_path().into(),
        root_snapshot: selected.snapshot().clone(),
    };
    let previous = previous.map(|record| ManagedStoreBinding {
        approval: record.clone(),
        ..expected.clone()
    });
    if previous
        .as_ref()
        .is_some_and(|previous| !same_identity(previous, &expected))
    {
        return Err(invalid());
    }
    let application =
        ApplicationScope::new(authorized.app_id.clone(), "Managed application folder")?;
    let (binding, config) = {
        let _lock = storage::lock(&config_root)?;
        check_store(&config_root, Some(&expected))?;
        application_scope::check_marker(&config_root, Some(&application))?;
        let bytes = storage::read_optional(&config_root, CONFIG)?.ok_or_else(invalid)?;
        let saved: ManagedConfig = serde_json::from_slice(&bytes)?;
        if saved.version != 1
            || (saved.binding != expected && previous.as_ref() != Some(&saved.binding))
        {
            return Err(invalid());
        }
        validate_config(&saved.config)?;
        application_scope::check_config(&saved.config, Some(&application))?;
        if saved.config.sets.len() != 1 {
            return Err(invalid());
        }
        validate_bound_set(&saved.binding, &saved.config.sets[0])?;
        (saved.binding, saved.config)
    };
    let mut engine = SyncEngine {
        attachment_roots: storage::DirectoryOpen::Create,
        native_session: None,
        managed_binding: Some(binding.clone()),
        application: Some(application),
        config_root,
        config_path: store.selected_path().into(),
        config,
        endpoint_path: None,
        provider_endpoint: None,
    };
    // Revalidate the exact exclusive token, then repair only the actual saved
    // binding. A concurrent rebind is rejected when recover_recorded locks/reloads.
    check_authority(authority, authorized, current_provider_instance)?;
    selected.verify_snapshot(&binding.root_snapshot)?;
    store.verify_current()?;
    let closure = recover_recorded(&mut engine, &binding, &root)?;
    Ok(ManagedRecoveryResult {
        closure,
        saved_approval: binding.approval,
    })
}
