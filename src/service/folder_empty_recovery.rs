//! Cleanup-only owner for future fully bound empty staging directories.
//! No legacy adoption, transfer replay, publication or notification completion.
use super::*;
use crate::service::folder_upload_linux_io::recovery::{
    EmptyStageOwner, LedgerOwner, PreparedRetirement, RecoveryAnchor, RetiredStorage, Retirement,
};
use centeral_sdk::live_folder_catalog::ExportState;

/// Owns a newly selected read-only Review and its actual maintenance jobs. It has
/// no Start, additions preparation, export or session method. Construction is
/// effect-free so the caller can retain this owner before its first await.
pub struct EmptyUploadRecovery {
    review: Review,
    anchor: RecoveryAnchor,
    ledger: LedgerOwner,
    stage: Arc<SyncMutex<Option<EmptyStageOwner>>>,
    retired_storage: Arc<SyncMutex<Option<RetiredStorage>>>,
    retirement_job: Option<Arc<Job>>,
    inspected: bool,
    storage_completed: bool,
}
/// Closing the NEW owner is separate from completing its saved local intent.
/// A releasable owner with retained Prepared evidence remains unresolved; this
/// type carries no authority to mark the historical upload journal retired.
pub struct EmptyRecoveryClosure {
    pub owner: Closure,
    pub retained_retirement: Option<Retirement>,
}
impl Review {
    pub fn into_empty_upload_recovery(
        self,
        anchor: RecoveryAnchor,
        ledger: &LedgerOwner,
    ) -> EmptyUploadRecovery {
        EmptyUploadRecovery {
            review: self,
            anchor,
            ledger: ledger.shared(),
            stage: Arc::new(SyncMutex::new(None)),
            retired_storage: Arc::new(SyncMutex::new(None)),
            retirement_job: None,
            inspected: false,
            storage_completed: false,
        }
    }
}

/// Called with the current service state retained through each destructive IO
/// admission. The old Provider is provenance; only the current actual review is
/// authorized. An absent advertisement is Unknown, never never-published proof.
fn validate_context(
    service: &CenteralService,
    state: &ServiceState,
    owner: &Arc<Owner>,
    anchor: &RecoveryAnchor,
) -> Result<()> {
    anchor
        .scope
        .validate()
        .map_err(|_| "Invalid saved recovery scope")?;
    let scope = &anchor.scope;
    if owner.stop.load(Ordering::Acquire)
        || service.persistent_forward_instance != owner.provider_instance
        || state.local_public_key != scope.account
        || state.current_device_id != scope.device
        || owner.approved.account != scope.account
        || owner.approved.device != scope.device
        || owner.approved.app != scope.resource.app_id
        || owner.approved.resource != scope.resource
        || owner.approved.public_key != scope.public_key
        || state.pending_resource_deletions.contains(&scope.resource)
    {
        return Err("Saved recovery account or resource changed".into());
    }
    confirm_audience(state, owner)?;
    let entity = resource_entity_id(&scope.resource);
    let mut resources = state
        .resources
        .iter()
        .filter(|resource| resource.key == scope.resource);
    let resource = resources
        .next()
        .ok_or("Saved recovery resource unavailable")?;
    if resources.next().is_some()
        || resource.public_key != scope.public_key
        || state.resource_owners.get(&entity) != Some(&scope.account)
        || !resource_access::current_access(state, resource).can_write
        || owner
            .policy_root
            .lock()
            .map_err(|_| "Selected recovery root unavailable")?
            .as_deref()
            != Some(anchor.root.birth_identity.as_str())
    {
        return Err("Saved recovery local ownership or root changed".into());
    }
    super::super::folder_read_policy::validate_retired_recovery_binding(
        state,
        scope,
        &anchor.root.birth_identity,
    )?;
    let descriptor = super::super::folder_read_advertisement::folder_export_descriptor(
        state,
        &scope.resource,
        &scope.public_key,
        &scope.device,
    )?
    .ok_or("Saved export publication is unknown; cleanup remains unavailable")?;
    if descriptor.state != ExportState::Stopped
        || descriptor.export_id != scope.target.export_id
        || descriptor.export_revision != scope.target.export_revision
        || descriptor.host_account != scope.account
        || descriptor.host_device != scope.device
        || descriptor.resource_public_key != scope.public_key
    {
        return Err("Saved export is not exactly stopped; cleanup remains unavailable".into());
    }
    // Notification debt is distinct and must remain exact, not be removed or
    // treated as a peer acknowledgment by local storage cleanup.
    if let Some(pending) = state
        .folder_stop_notifications
        .get(&entity)
        .and_then(|hosts| hosts.get(&scope.device))
        && (pending.resource != scope.resource
            || pending.descriptor != descriptor
            || pending.token.len() != 32
            || !pending.token.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err("Saved withdrawal evidence changed".into());
    }
    let owners = service
        .folder_linux
        .owners
        .lock()
        .map_err(|_| "Folder owner registry unavailable")?;
    if owners.values().any(|other| {
        !Arc::ptr_eq(other, owner)
            && other.approved.resource == scope.resource
            && other.approved.public_key == scope.public_key
            && other.approved.device == scope.device
            && other
                .projection
                .lock()
                .map_or(true, |projection| !projection.io_joined)
    }) {
        return Err("Another original folder owner remains active".into());
    }
    Ok(())
}
/// Directory fsync alone cannot turn an arbitrary memory snapshot into a
/// durable Stopped proof. Read the ordinary authenticated registry while the
/// current service-state lock excludes its normal writers, then compare exact
/// publication/ownership/debt fields. Missing or mismatched disk state refuses.
fn validate_persisted_stop(
    service: &CenteralService,
    state: &ServiceState,
    anchor: &RecoveryAnchor,
) -> Result<()> {
    service.sync_folder_withdrawal_barrier()?;
    let saved = load_state(&service.base_path, service.state_key.as_ref())?;
    let scope = &anchor.scope;
    super::super::folder_read_policy::validate_retired_recovery_binding(
        &saved,
        scope,
        &anchor.root.birth_identity,
    )?;
    let entity = resource_entity_id(&scope.resource);
    let current = super::super::folder_read_advertisement::folder_export_descriptor(
        state,
        &scope.resource,
        &scope.public_key,
        &scope.device,
    )?;
    let durable = super::super::folder_read_advertisement::folder_export_descriptor(
        &saved,
        &scope.resource,
        &scope.public_key,
        &scope.device,
    )?;
    if saved.local_public_key != scope.account
        || saved.current_device_id != scope.device
        || saved.resource_owners.get(&entity) != Some(&scope.account)
        || saved.pending_resource_deletions.contains(&scope.resource)
        || current.is_none()
        || durable != current
        || durable
            .as_ref()
            .is_none_or(|value| value.state != ExportState::Stopped)
        || saved
            .folder_stop_notifications
            .get(&entity)
            .and_then(|hosts| hosts.get(&scope.device))
            != state
                .folder_stop_notifications
                .get(&entity)
                .and_then(|hosts| hosts.get(&scope.device))
    {
        return Err("Saved export retirement is not durably established".into());
    }
    Ok(())
}
fn release_joined_job(owner: &Arc<Owner>, key: &str, job: &Arc<Job>) -> Result<()> {
    let mut jobs = owner
        .maintenance
        .lock()
        .map_err(|_| "Recovery job owner unavailable")?;
    if jobs
        .get(key)
        .is_none_or(|current| !Arc::ptr_eq(current, job))
    {
        return Err("Original recovery job identity changed".into());
    }
    jobs.remove(key);
    Ok(())
}
impl EmptyUploadRecovery {
    pub fn stop_handle(&self) -> Stop {
        self.review.stop_handle()
    }
    pub fn provider_instance(&self) -> &str {
        self.review.provider_instance()
    }
    pub fn projection(&self) -> Result<Projection> {
        self.review.projection()
    }

    /// Revalidate an already-read report after optional cleanup qualification
    /// fails. This grants no cleanup eligibility and does not hide an unjoined
    /// inspection job. The app must also revalidate its full current binding.
    pub async fn validate_read_current(&self) -> Result<()> {
        self.review.ready().await?;
        let jobs = self
            .review
            .owner
            .maintenance
            .lock()
            .map_err(|_| "Recovery inspection ownership unavailable")?;
        if jobs.contains_key("empty-upload-recovery-inspection") {
            return Err("Original recovery inspection remains owned".into());
        }
        Ok(())
    }

    pub async fn inspect(&mut self) -> Result<()> {
        if self.inspected
            || self.storage_completed
            || self
                .stage
                .lock()
                .map_err(|_| "Recovery owner unavailable")?
                .is_some()
        {
            return Err("Original empty recovery review already entered".into());
        }
        self.review.ready().await?;
        let state = self.review.service.state.lock().await;
        validate_context(
            &self.review.service,
            &state,
            &self.review.owner,
            &self.anchor,
        )?;
        validate_persisted_stop(&self.review.service, &state, &self.anchor)?;
        let owner = self.review.owner.clone();
        let original = owner.clone();
        let anchor = self.anchor.clone();
        let ledger = self.ledger.shared();
        let stage = self.stage.clone();
        let job = owner.maintenance_job("empty-upload-recovery-inspection", || {
            Job::new(tokio::spawn(async move {
                let retained = original.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let root = retained
                        .root
                        .lock()
                        .map_err(|_| "Selected recovery root unavailable")?;
                    let root = root.as_ref().ok_or("Selected recovery root unavailable")?;
                    let opened =
                        EmptyStageOwner::open(root.upload_root(&retained.stop)?, anchor, &ledger)?;
                    *stage.lock().map_err(|_| "Recovery owner unavailable")? = Some(opened);
                    root.check(&retained.stop)?;
                    Ok(())
                })
                .await
                .map_err(|_| "Recovery inspection worker ownership unresolved".to_owned())
                .and_then(|value| value);
                if let Ok(mut admission) = original.admission.lock() {
                    *admission = false;
                }
                result
            }))
        })?;
        let (joined, result) = job.join().await;
        if !joined {
            return Err("Original recovery inspection remains owned".into());
        }
        release_joined_job(&self.review.owner, "empty-upload-recovery-inspection", &job)?;
        result?;
        validate_context(
            &self.review.service,
            &state,
            &self.review.owner,
            &self.anchor,
        )?;
        self.inspected = true;
        Ok(())
    }
    pub fn pending_retirement(&self) -> Option<Retirement> {
        self.stage
            .lock()
            .ok()
            .and_then(|stage| stage.as_ref().and_then(EmptyStageOwner::pending_retirement))
    }
    /// Call before completion publication as well as before mutation. The app
    /// separately revalidates its complete current AppRegistrationBinding and
    /// exact saved journal. No locator or stopped PID supplies these checks.
    pub async fn validate_current(&self) -> Result<()> {
        let state = self.review.service.state.lock().await;
        validate_context(
            &self.review.service,
            &state,
            &self.review.owner,
            &self.anchor,
        )
    }
    pub async fn retire(&mut self, prepared: PreparedRetirement) -> Result<RetiredStorage> {
        if !self.inspected
            || self.storage_completed
            || self
                .retired_storage
                .lock()
                .map_err(|_| "Storage retirement receipt unavailable")?
                .is_some()
        {
            return Err("Empty recovery is not confirmed or already has an actual outcome".into());
        }
        let state = self.review.service.state.lock().await;
        validate_context(
            &self.review.service,
            &state,
            &self.review.owner,
            &self.anchor,
        )?;
        validate_persisted_stop(&self.review.service, &state, &self.anchor)?;
        let owner = self.review.owner.clone();
        let original = owner.clone();
        let stage = self.stage.clone();
        let value = self.retired_storage.clone();
        let job = owner.maintenance_job("empty-upload-recovery-retirement", || {
            Job::new(tokio::spawn(async move {
                let retained = original.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let root = retained
                        .root
                        .lock()
                        .map_err(|_| "Selected recovery root unavailable")?;
                    let root = root.as_ref().ok_or("Selected recovery root unavailable")?;
                    root.check(&retained.stop)?;
                    let mut stage = stage
                        .lock()
                        .map_err(|_| "Original recovery owner unavailable")?;
                    let stage = stage
                        .as_mut()
                        .ok_or("Original recovery owner unavailable")?;
                    let receipt = stage.retire(prepared, &retained.stop)?;
                    *value
                        .lock()
                        .map_err(|_| "Storage retirement receipt unavailable")? = Some(receipt);
                    Ok(())
                })
                .await
                .map_err(|_| "Recovery retirement worker ownership unresolved".to_owned())
                .and_then(|value| value);
                if let Ok(mut admission) = original.admission.lock() {
                    *admission = false;
                }
                result
            }))
        })?;
        self.retirement_job = Some(job.clone());
        let (joined, result) = job.join().await;
        if !joined {
            return Err("Original recovery retirement remains owned".into());
        }
        release_joined_job(&self.review.owner, "empty-upload-recovery-retirement", &job)?;
        result?;
        // Return the actual local outcome even if Stop was requested after the
        // entered mutation. It is NOT permission to publish ledger completion;
        // the caller must revalidate current context before that separate step.
        drop(state);
        self.take_retired_storage()?
            .ok_or("Storage retirement receipt unavailable".into())
    }
    /// Transfer the real retained local outcome to the actor after an observed
    /// job outcome/close; never synthesize it from path absence. A current-context
    /// failure may prevent Completed publication but must not erase this proof.
    pub fn take_retired_storage(&mut self) -> Result<Option<RetiredStorage>> {
        let mut output = self
            .retired_storage
            .lock()
            .map_err(|_| "Storage retirement receipt unavailable")?;
        if output.is_some()
            && !self.retirement_job.as_ref().is_some_and(|job| {
                job.result
                    .lock()
                    .is_ok_and(|result| result.as_ref().is_some_and(|(joined, _)| *joined))
            })
        {
            return Err("Original recovery retirement outcome is not joined".into());
        }
        let receipt = output.take();
        if receipt.is_some() {
            self.storage_completed = true;
        }
        Ok(receipt)
    }
    pub async fn close(&self) -> EmptyRecoveryClosure {
        let mut owner = self.review.close().await;
        let retained_retirement = match self.stage.lock() {
            Ok(mut stage) => {
                let evidence = stage.as_ref().and_then(EmptyStageOwner::pending_retirement);
                if owner.can_release_current_owner() {
                    *stage = None;
                }
                evidence
            }
            Err(_) => {
                owner.local_upload_cleanup_complete = false;
                owner
                    .errors
                    .push("Original recovery descriptor ownership is unavailable".into());
                None
            }
        };
        // Do not clear retired_storage: the actor explicitly takes/records its
        // actual joined outcome. A lost proof remains Prepared/Unresolved after
        // restart; ordinary owner closure never marks a storage intent complete.
        EmptyRecoveryClosure {
            owner,
            retained_retirement,
        }
    }
}

#[cfg(test)]
#[path = "folder_empty_recovery_tests.rs"]
mod tests;
