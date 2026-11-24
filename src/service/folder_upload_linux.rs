//! Original Linux upload jobs, independent of readonly v1 request decoding.
use super::*;
use crate::service::folder_upload_linux_io as storage;
use centeral_sdk::{
    live_folder_policy::{FolderPolicy, FolderPolicyState},
    live_folder_upload as upload,
};
use storage::recovery::{LedgerOwner, RecoveryAnchor};

/// Account-level additions eligibility from one original state snapshot.
/// Actual remote device/session admission is independently checked per request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewFileUploadAccount {
    pub account: String,
    pub can_add_new_files: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewFileUploadAudience {
    /// Exact scope/root binding, policy revision, names/groups and read-only
    /// rights remain intact; effective.write is never repurposed.
    pub policy: FolderPolicyState,
    pub linked_devices: Vec<AudienceDevice>,
    pub prospective: bool,
    pub accounts: Vec<NewFileUploadAccount>,
}
fn additions_audience(
    state: &ServiceState,
    approved: &ApprovedExport,
    policy: FolderPolicyState,
    prospective: bool,
) -> NewFileUploadAudience {
    let accounts = policy
        .audience
        .iter()
        .map(|rights| NewFileUploadAccount {
            account: rights.account.clone(),
            can_add_new_files: super::super::folder_read_policy::upload_rights_allow(rights),
        })
        .collect();
    NewFileUploadAudience {
        policy,
        linked_devices: audience(state, approved).linked_devices,
        prospective,
        accounts,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewFileUploadReview {
    pub profile: upload::UploadProfile,
    /// Present only after this original root's fresh explicit dual-profile review.
    pub alternate_profile: Option<upload::UploadProfile>,
    pub new_file_only: bool,
    pub max_file_bytes: u64,
    pub max_receiving_bytes: u64,
    pub staging_name: String,
    /// Present only for a freshly prepared, fully bound future recovery owner.
    pub recovery_anchor: Option<RecoveryAnchor>,
    pub audience: NewFileUploadAudience,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalUploadReceipt {
    pub profile: upload::UploadProfile,
    pub session: String,
    pub peer_account: String,
    pub receipt: upload::Receipt,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewFileUploadCleanup {
    pub storage_entered: bool,
    pub staging_retired: bool,
    pub recovery_locator: Option<String>,
    pub receipts: Vec<LocalUploadReceipt>,
}

impl Review {
    /// Explicit local addition consent, never called by ordinary readonly Start.
    /// Actual private staging/publication support is established on the retained
    /// selected root. Saved requested Write alone never reaches this method.
    pub async fn prepare_new_file_uploads(
        &mut self,
        policy: FolderPolicy,
    ) -> Result<NewFileUploadReview> {
        self.prepare_upload_profile(policy, upload::UploadProfile::LegacyV1)
            .await
    }
    /// Fresh explicit larger-file review; never upgrades an existing prepared owner.
    pub async fn prepare_new_file_uploads_with_limits(
        &mut self,
        policy: FolderPolicy,
        limits: upload::UploadLimits,
    ) -> Result<NewFileUploadReview> {
        self.prepare_upload_profile(policy, upload::UploadProfile::StreamV2 { limits })
            .await
    }
    /// Fresh explicit consent for base32KiB and one larger alternate on ONE Store.
    pub async fn prepare_new_file_uploads_with_large_chunks(
        &mut self,
        policy: FolderPolicy,
    ) -> Result<NewFileUploadReview> {
        self.prepare_upload_approval(policy, upload::UploadApproval::with_large_chunks())
            .await
    }
    async fn prepare_upload_profile(
        &mut self,
        policy: FolderPolicy,
        profile: upload::UploadProfile,
    ) -> Result<NewFileUploadReview> {
        let approval =
            upload::UploadApproval::single(profile).map_err(|_| "Invalid upload limits")?;
        self.prepare_upload_approval(policy, approval).await
    }
    /// Main's normal new preparation binds the real requester-ledger owner before
    /// writing new-format staging. It cannot adopt or upgrade an old Store.
    pub async fn prepare_new_file_uploads_with_recovery(
        &mut self,
        policy: FolderPolicy,
        ledger: &LedgerOwner,
    ) -> Result<NewFileUploadReview> {
        self.prepare_upload_approval_with_recovery(
            policy,
            upload::UploadApproval::with_large_chunks(),
            Some(ledger.shared()),
        )
        .await
    }
    async fn prepare_upload_approval(
        &mut self,
        policy: FolderPolicy,
        approval: upload::UploadApproval,
    ) -> Result<NewFileUploadReview> {
        self.prepare_upload_approval_with_recovery(policy, approval, None)
            .await
    }
    async fn prepare_upload_approval_with_recovery(
        &mut self,
        policy: FolderPolicy,
        approval: upload::UploadApproval,
        ledger: Option<LedgerOwner>,
    ) -> Result<NewFileUploadReview> {
        approval.validate().map_err(|_| "Invalid upload approval")?;
        let profile = approval.base();
        if !policy.ceiling.write {
            return Err("New-file additions require explicit Write review".into());
        }
        {
            let state = self.service.state.lock().await;
            if !CenteralService::app_accepts_protocol(
                &state,
                &self.owner.approved.app,
                profile.protocol(),
            ) {
                return Err("Register the new-file upload protocol before explicit review".into());
            }
        }
        let preview = self.preview_policy(policy).await?;
        let job = {
            let sealed = self
                .owner
                .lifecycle
                .lock()
                .map_err(|_| "Upload lifecycle unavailable")?;
            let mut admission = self
                .owner
                .admission
                .lock()
                .map_err(|_| "Upload admission unavailable")?;
            let mut preparing = self
                .owner
                .upload_preparing
                .lock()
                .map_err(|_| "Upload review unavailable")?;
            if *sealed
                || *admission
                || preparing.is_some()
                || self.owner.stop.load(Ordering::Acquire)
            {
                return Err("Original upload review unavailable".into());
            }
            let expected_durable_root = if ledger.is_some() {
                self.owner
                    .policy_root
                    .lock()
                    .map_err(|_| "Folder policy root unavailable")?
                    .clone()
            } else {
                None
            };
            *admission = true;
            let owner = self.owner.clone();
            let intent = preview.update;
            let job = Job::new(tokio::spawn(async move {
                let original = owner.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let root = original
                        .root
                        .lock()
                        .map_err(|_| "Original root unavailable")?;
                    let root = root.as_ref().ok_or("Original root unavailable")?;
                    let root_dir = root.upload_root(&original.stop)?;
                    let store = if let Some(ledger) = ledger.as_ref() {
                        storage::Store::prepare_recoverable(
                            root_dir,
                            approval,
                            intent.scope.clone(),
                            expected_durable_root.as_deref(),
                            ledger,
                        )?
                    } else if approval.alternate().is_some() {
                        storage::Store::prepare_approval(root_dir, approval)?
                    } else if profile.is_legacy() {
                        storage::Store::prepare(root_dir)?
                    } else {
                        storage::Store::prepare_for(root_dir, profile)?
                    };
                    let mut retained = original
                        .upload_store
                        .lock()
                        .map_err(|_| "Upload storage unavailable")?;
                    *retained = Some(store);
                    retained
                        .as_mut()
                        .ok_or("Upload storage unavailable")?
                        .initialize()?;
                    root.check(&original.stop)?;
                    *original
                        .upload_intent
                        .lock()
                        .map_err(|_| "Upload review unavailable")? = Some(intent);
                    Ok(())
                })
                .await
                .map_err(|_| "Upload opening worker ownership unresolved".to_owned())
                .and_then(|value| value);
                if let Ok(mut admission) = owner.admission.lock() {
                    *admission = false;
                }
                if result.is_err() {
                    owner.stop();
                }
                result
            }));
            *preparing = Some(job.clone());
            job
        };
        let (joined, result) = job.join().await;
        if !joined {
            return Err("Original upload review remains owned".into());
        }
        result?;
        self.new_file_upload_review()
            .await?
            .ok_or_else(|| "Upload capability unavailable".into())
    }
    /// Refreshes only the already prepared original capability. A policy edit,
    /// changed audience or Stop cannot silently renew the local consent.
    pub async fn new_file_upload_review(&self) -> Result<Option<NewFileUploadReview>> {
        if self.transferred {
            return Err("Original upload review was consumed".into());
        }
        self.ready().await?;
        let state = self.service.state.lock().await;
        self.service.folder_reads.with_active_admission(|| {
            let stopped = self.owner.signal.borrow();
            if *stopped {
                return Err("Original upload review stopped".into());
            }
            confirm_audience(&state, &self.owner)?;
            let prepared = self
                .owner
                .upload_intent
                .lock()
                .map_err(|_| "Upload review unavailable")?
                .clone();
            let Some(prepared) = prepared else {
                return Ok(None);
            };
            if self
                .owner
                .policy_intent
                .lock()
                .map_err(|_| "Folder policy review unavailable")?
                .as_ref()
                != Some(&prepared)
            {
                return Err("Prepared additions policy changed; cancel this review".into());
            }
            let root = self
                .owner
                .policy_root
                .lock()
                .map_err(|_| "Folder policy root unavailable")?
                .clone();
            let policy = super::super::folder_read_policy::prospective(
                &state,
                &self.service.persistent_forward_instance,
                &self.owner.approved,
                root.as_deref(),
                Some(&prepared),
            )?;
            let store = self
                .owner
                .upload_store
                .lock()
                .map_err(|_| "Upload storage unavailable")?;
            let store = store.as_ref().ok_or("Upload capability unavailable")?;
            let profile = store.profile();
            Ok(Some(NewFileUploadReview {
                profile,
                alternate_profile: store.approval().alternate(),
                new_file_only: true,
                max_file_bytes: profile.limits().max_file_bytes,
                max_receiving_bytes: profile.limits().max_receiving_bytes,
                staging_name: store.staging_name().into(),
                recovery_anchor: store.recovery_anchor(),
                audience: additions_audience(&state, &self.owner.approved, policy, true),
            }))
        })
    }
    /// Read-only reconstruction report under this freshly selected RootProof.
    /// It never reapproves writes, resumes an upload, or removes recovery files.
    pub async fn inspect_upload_recovery(
        &self,
        staging_name: String,
    ) -> Result<storage::RecoveryReport> {
        self.ready().await?;
        let root = self.owner.root.clone();
        let stop = self.owner.stop.clone();
        let output = Arc::new(SyncMutex::new(None));
        let value = output.clone();
        let job = self
            .owner
            .maintenance_job("upload-recovery-inspection", || {
                let owner = self.owner.clone();
                Job::new(tokio::spawn(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        let root = root.lock().map_err(|_| "Original root unavailable")?;
                        let root = root.as_ref().ok_or("Original root unavailable")?;
                        let report =
                            storage::inspect_recovery(&root.upload_root(&stop)?, &staging_name)?;
                        *value.lock().map_err(|_| "Recovery report unavailable")? = Some(report);
                        Ok(())
                    })
                    .await
                    .map_err(|_| "Recovery inspection worker ownership unresolved".to_owned())
                    .and_then(|value| value);
                    if let Ok(mut admission) = owner.admission.lock() {
                        *admission = false;
                    }
                    result
                }))
            })?;
        let (joined, result) = job.join().await;
        if !joined {
            return Err("Recovery inspection remains owned".into());
        }
        result?;
        self.owner
            .maintenance
            .lock()
            .map_err(|_| "Recovery ownership unavailable")?
            .remove("upload-recovery-inspection");
        output
            .lock()
            .map_err(|_| "Recovery report unavailable")?
            .take()
            .ok_or("Recovery report unavailable".into())
    }
}
impl Export {
    /// Current additions-only eligibility. A stopped/unarmed owner never
    /// inherits the previous prepared audience as a current capability.
    pub async fn new_file_upload_audience(&self) -> Result<Option<NewFileUploadAudience>> {
        let state = self.service.state.lock().await;
        if self.owner.stop.load(Ordering::Acquire) {
            return Ok(None);
        }
        if state.local_public_key != self.owner.approved.account
            || state.current_device_id != self.owner.approved.device
        {
            return Err("Original upload account changed".into());
        }
        let policy = self
            .service
            .folder_policy_projection(&state, &self.owner.approved)?;
        if !self
            .service
            .folder_uploads_armed(&state, &self.owner.approved, &self.owner.signal)?
        {
            return Ok(None);
        }
        Ok(Some(additions_audience(
            &state,
            &self.owner.approved,
            policy,
            false,
        )))
    }
    pub(super) async fn dispatch_upload(
        &self,
        session: &str,
        request: upload::Request,
    ) -> Result<()> {
        let binding = self
            .service
            .folder_upload_binding(&self.owner.approved, session)
            .await?;
        let key = (session.to_owned(), request.id);
        let job = {
            let sealed = self
                .owner
                .lifecycle
                .lock()
                .map_err(|_| "Upload lifecycle unavailable")?;
            let mut jobs = self
                .owner
                .upload_jobs
                .lock()
                .map_err(|_| "Upload workers unavailable")?;
            let mut highest = self
                .owner
                .upload_requests
                .lock()
                .map_err(|_| "Upload request history unavailable")?;
            if *sealed
                || self.owner.stop.load(Ordering::Acquire)
                || request.id <= highest.get(session).copied().unwrap_or(0)
                // A cancelled concurrent caller cannot let Get overtake a still
                // pending Begin before Store registration. Only actual join
                // removes the earlier per-session admission/output job.
                || jobs.keys().any(|(original,_)|original==session)
                || jobs.len() >= upload::MAX_OPERATIONS
            {
                return Err("Upload request retired or capacity unavailable".into());
            }
            highest.insert(session.to_owned(), request.id);
            let owner = self.owner.clone();
            let service = self.service.clone();
            let job = Job::new(tokio::spawn(async move {
                let id = request.id;
                #[cfg(test)]
                let observation = match &request.command {
                    upload::Command::Chunk {
                        operation,
                        offset,
                        bytes,
                    } if tracing::enabled!(target: "centeral::upload_attribution", tracing::Level::INFO) =>
                    {
                        let key = chunk_observation(
                            &binding,
                            request.id,
                            *operation,
                            *offset,
                            bytes.len(),
                            "process",
                        );
                        Some((key, std::time::Instant::now()))
                    }
                    _ => None,
                };
                let result = process(&service, &owner, &binding, request).await;
                #[cfg(test)]
                if let Some((key, started)) = observation {
                    finish_chunk_observation(key, started, &result);
                }
                let reply = match result {
                    Ok(reply) => reply,
                    Err(_) => upload::Reply::Failed {
                        code: upload::Failure::Unavailable,
                    },
                };
                service
                    .send_folder_upload_reply(
                        &owner.approved,
                        &binding.session,
                        &upload::Response { id, reply },
                        &owner.signal,
                    )
                    .await
            }));
            jobs.insert(key.clone(), job.clone());
            job
        };
        let (joined, result) = job.join().await;
        if !joined {
            return Err("Upload worker or output remains unresolved".into());
        }
        self.owner
            .upload_jobs
            .lock()
            .map_err(|_| "Upload ownership unavailable")?
            .remove(&key);
        result
    }
    /// Same-process original-owner receipt recovery after Stop. This is not
    /// remote restart recovery or permission to publish another file.
    pub fn upload_results(&self) -> Result<Vec<LocalUploadReceipt>> {
        self.stop_handle().upload_results()
    }
    pub async fn acknowledge_upload(&self, receipt: LocalUploadReceipt) -> Result<()> {
        self.stop_handle().acknowledge_upload(receipt).await
    }
}
impl Stop {
    /// Actual joined cleanup facts. Empty receipts alone do not prove staging
    /// retirement: initialization or final directory sync may still be owed.
    pub fn upload_cleanup(&self) -> Result<NewFileUploadCleanup> {
        let _close = self
            .owner
            .close_gate
            .try_lock()
            .map_err(|_| "Original upload cleanup is still owned")?;
        let view = self.owner.projection()?;
        if !self.owner.stop.load(Ordering::Acquire)
            || !view.io_joined
            || !view.provider_outputs_settled
        {
            return Err("Stop and join original uploads before cleanup observation".into());
        }
        let store = self
            .owner
            .upload_store
            .lock()
            .map_err(|_| "Upload storage unavailable")?;
        Ok(match store.as_ref() {
            None => NewFileUploadCleanup {
                storage_entered: false,
                staging_retired: true,
                recovery_locator: None,
                receipts: Vec::new(),
            },
            Some(store) => NewFileUploadCleanup {
                storage_entered: true,
                staging_retired: store.staging_retired(),
                recovery_locator: (!store.staging_retired()).then(|| store.staging_name().into()),
                receipts: store
                    .receipts()
                    .into_iter()
                    .map(|(binding, receipt)| LocalUploadReceipt {
                        profile: binding.profile,
                        session: binding.session,
                        peer_account: binding.peer_account,
                        receipt,
                    })
                    .collect(),
            },
        })
    }
    /// Stable original staging locator for explicit read-only inspection after a
    /// later process restart. This is not an upload authorization or resume token.
    pub fn upload_recovery_locator(&self) -> Result<Option<String>> {
        Ok(self
            .owner
            .upload_store
            .lock()
            .map_err(|_| "Upload storage unavailable")?
            .as_ref()
            .map(|store| store.staging_name().to_owned()))
    }
    pub fn upload_results(&self) -> Result<Vec<LocalUploadReceipt>> {
        let view = self.owner.projection()?;
        if !view.io_joined {
            return Err("Original upload workers remain owned".into());
        }
        let store = self
            .owner
            .upload_store
            .lock()
            .map_err(|_| "Upload storage unavailable")?;
        Ok(store.as_ref().map_or_else(Vec::new, |store| {
            store
                .receipts()
                .into_iter()
                .map(|(binding, receipt)| LocalUploadReceipt {
                    profile: binding.profile,
                    session: binding.session,
                    peer_account: binding.peer_account,
                    receipt,
                })
                .collect()
        }))
    }
    /// Explicit acknowledgement after actual Stop/IO/output closure. The retained
    /// job survives a cancelled caller; a later exact acknowledgement joins it.
    /// It removes only original staging and never reopens write admission.
    pub async fn acknowledge_upload(&self, receipt: LocalUploadReceipt) -> Result<()> {
        let _close = self.owner.close_gate.lock().await;
        let view = self.owner.projection()?;
        let prior = self
            .owner
            .upload_ack
            .lock()
            .map_err(|_| "Upload acknowledgement ownership unavailable")?
            .clone();
        let job = if let Some((expected, job)) = prior {
            let (joined, result) = job.join().await;
            if !joined {
                return Err("Upload acknowledgement worker remains unresolved".into());
            }
            if expected == receipt && result.is_ok() {
                self.owner
                    .projection
                    .lock()
                    .map_err(|_| "Upload closure unavailable")?
                    .io_joined = true;
                return Ok(());
            }
            if !joined || result.is_err() && expected != receipt {
                return Err("Recover the original upload acknowledgement first".into());
            }
            if !view.provider_outputs_settled {
                return Err("Original outputs remain owned".into());
            }
            self.start_upload_ack(receipt.clone())?
        } else {
            if !view.io_joined
                || !view.provider_outputs_settled
                || !self.owner.stop.load(Ordering::Acquire)
            {
                return Err("Stop and join original uploads before acknowledgement".into());
            }
            self.start_upload_ack(receipt.clone())?
        };
        let (joined, result) = job.join().await;
        if joined {
            self.owner
                .projection
                .lock()
                .map_err(|_| "Upload closure unavailable")?
                .io_joined = true;
        }
        if !joined {
            return Err("Upload acknowledgement worker remains unresolved".into());
        }
        result
    }
    fn start_upload_ack(&self, receipt: LocalUploadReceipt) -> Result<Arc<Job>> {
        let mut retained = self
            .owner
            .upload_ack
            .lock()
            .map_err(|_| "Upload acknowledgement ownership unavailable")?;
        self.owner
            .projection
            .lock()
            .map_err(|_| "Upload closure unavailable")?
            .io_joined = false;
        let store = self.owner.upload_store.clone();
        let expected = receipt.clone();
        let job = Job::new(tokio::spawn(async move {
            tokio::task::spawn_blocking(move || {
                let mut store = store.lock().map_err(|_| "Upload storage unavailable")?;
                let store = store
                    .as_mut()
                    .ok_or("Original upload storage unavailable")?;
                store.acknowledge_local(
                    &expected.session,
                    &expected.peer_account,
                    &expected.receipt,
                    expected.profile,
                )
            })
            .await
            .map_err(|_| "Upload acknowledgement worker ownership unresolved".to_owned())
            .and_then(|value| value)
        }));
        *retained = Some((receipt, job.clone()));
        Ok(job)
    }
}
#[cfg(test)]
fn chunk_observation(
    binding: &storage::Binding,
    request: u64,
    operation: u64,
    offset: u64,
    bytes: usize,
    layer: &str,
) -> serde_json::Value {
    let key = serde_json::json!({
        "session": hex::encode(<sha2::Sha256 as sha2::Digest>::digest(binding.session.as_bytes())),
        "operation": operation, "request": request, "offset": offset, "bytes": bytes,
        "layer": layer, "edge": "start", "elapsed_ns": null, "ok": null,
    });
    tracing::info!(target: "centeral::upload_attribution", code = "upload_chunk_attribution", sample = %key);
    key
}

#[cfg(test)]
fn finish_chunk_observation<T>(
    mut key: serde_json::Value,
    started: std::time::Instant,
    result: &Result<T>,
) {
    let elapsed = u64::try_from(started.elapsed().as_nanos()).ok();
    key["edge"] = serde_json::json!("finish");
    key["elapsed_ns"] = serde_json::json!(elapsed);
    key["ok"] = serde_json::json!(result.is_ok());
    tracing::info!(target: "centeral::upload_attribution", code = "upload_chunk_attribution", sample = %key);
}

async fn process(
    service: &CenteralService,
    owner: &Arc<Owner>,
    binding: &storage::Binding,
    request: upload::Request,
) -> Result<upload::Reply> {
    request
        .command
        .validate_for(&binding.profile)
        .map_err(|_| "Invalid original upload request")?;
    let command = request.command;
    if matches!(
        command,
        upload::Command::Capabilities | upload::Command::List { .. }
    ) || command.mutates()
    {
        if let Err(failure) = service
            .with_folder_upload_admission(&owner.approved, &binding.session, &owner.signal, || {
                Ok(())
            })
            .await
        {
            if matches!(command, upload::Command::Begin { .. }) {
                return Ok(upload::Reply::NotAdmitted {
                    operation: request.id,
                    code: upload::Failure::PermissionLost,
                });
            }
            return Err(failure);
        }
    } else {
        service
            .validate_folder_upload_recovery(&owner.approved, &binding.session)
            .await?;
    }
    if matches!(command, upload::Command::Capabilities) {
        return Ok(upload::Reply::Capabilities {
            max_file_bytes: binding.profile.limits().max_file_bytes,
            max_chunk_bytes: binding.profile.limits().max_chunk_bytes,
            new_file_only: true,
        });
    }
    if let upload::Command::Commit { operation } = command {
        let permit = owner
            .upload_store
            .lock()
            .map_err(|_| "Upload storage unavailable")?
            .as_mut()
            .ok_or("Upload capability unavailable")?
            .permit(binding, operation)?;
        service
            .with_folder_upload_admission(&owner.approved, &binding.session, &owner.signal, || {
                permit.admit()
            })
            .await?;
    }
    let original = owner.clone();
    let binding = binding.clone();
    tokio::task::spawn_blocking(move || {
        let mut store = original
            .upload_store
            .lock()
            .map_err(|_| "Upload storage unavailable")?;
        let store = store.as_mut().ok_or("Upload capability unavailable")?;
        match command {
            upload::Command::Capabilities => Err("Invalid upload storage command".into()),
            upload::Command::Get { operation } => {
                if operation < request.id && store.not_admitted(&binding, operation) {
                    Ok(upload::Reply::NotAdmitted {
                        operation,
                        code: upload::Failure::Unavailable,
                    })
                } else {
                    store
                        .get(&binding, operation)
                        .map(|receipt| upload::Reply::State { receipt })
                }
            }
            upload::Command::Cancel { operation } => store
                .cancel(&binding, operation)
                .map(|receipt| upload::Reply::State { receipt }),
            upload::Command::Forget { receipt } => {
                store.forget(&binding, &receipt)?;
                Ok(upload::Reply::Forgotten {
                    operation: receipt.operation,
                })
            }
            upload::Command::List { parent, cursor } => {
                let mut root = original
                    .root
                    .lock()
                    .map_err(|_| "Original upload root unavailable")?;
                let root = root.as_mut().ok_or("Original upload root unavailable")?;
                let output = root
                    .read(
                        &binding.session,
                        &FolderReadOperation::List {
                            directory: parent,
                            cursor,
                        },
                        &original.stop,
                        &AtomicBool::new(false),
                    )
                    .map_err(|_| "Original directory changed")?;
                let [page] = output.outputs.as_slice() else {
                    return Err("Original directory page unavailable".into());
                };
                Ok(upload::Reply::Directory { page: page.clone() })
            }
            command => {
                let stopped = AtomicBool::new(false);
                let (operation, parent) = match &command {
                    upload::Command::Begin { intent } => (request.id, intent.parent.clone()),
                    upload::Command::Chunk { operation, .. }
                    | upload::Command::Commit { operation } => {
                        (*operation, store.get(&binding, *operation)?.intent.parent)
                    }
                    _ => return Err("Invalid upload command".into()),
                };
                // An admitted commit cannot be relabeled by later Stop, but an
                // actual root/parent replacement still refuses publication.
                let stop = if matches!(command, upload::Command::Commit { .. }) {
                    &stopped
                } else {
                    original.stop.as_ref()
                };
                let parent = match (|| -> Result<cap_std::fs::Dir> {
                    let root = original
                        .root
                        .lock()
                        .map_err(|_| "Original upload root unavailable")?;
                    root.as_ref()
                        .ok_or("Original upload root unavailable")?
                        .upload_parent(&binding.session, &parent, stop)
                })() {
                    Ok(parent) => parent,
                    Err(failure) => {
                        if matches!(command, upload::Command::Begin { .. }) {
                            return Ok(upload::Reply::NotAdmitted {
                                operation,
                                code: upload::Failure::Changed,
                            });
                        }
                        if matches!(command, upload::Command::Commit { .. }) {
                            store.reject_admitted(&binding, operation)?;
                        }
                        return Err(failure);
                    }
                };
                let receipt = match command {
                    upload::Command::Begin { intent } => {
                        match store.begin(binding.clone(), operation, intent, parent) {
                            Ok(receipt) => receipt,
                            Err(failure) => {
                                if store.not_admitted(&binding, operation) {
                                    return Ok(upload::Reply::NotAdmitted {
                                        operation,
                                        code: upload::Failure::Capacity,
                                    });
                                }
                                return Err(failure);
                            }
                        }
                    }
                    #[cfg(not(test))]
                    upload::Command::Chunk { offset, bytes, .. } => {
                        store.chunk(&binding, operation, offset, &bytes, &parent)?
                    }
                    #[cfg(test)]
                    upload::Command::Chunk { offset, bytes, .. } => {
                        let observation = tracing::enabled!(target: "centeral::upload_attribution", tracing::Level::INFO).then(|| {
                            let key = chunk_observation(&binding, request.id, operation, offset, bytes.len(), "store");
                            (key, std::time::Instant::now())
                        });
                        let result = store.chunk(&binding, operation, offset, &bytes, &parent);
                        if let Some((key, started)) = observation { finish_chunk_observation(key, started, &result); }
                        result?
                    }
                    upload::Command::Commit { .. } => store.commit(&binding, operation, &parent)?,
                    _ => return Err("Invalid upload mutation".into()),
                };
                Ok(upload::Reply::State { receipt })
            }
        }
    })
    .await
    .map_err(|_| "Upload filesystem worker ownership unresolved".to_owned())?
}
