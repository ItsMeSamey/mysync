//! Trusted platform access to one original Provider's live-folder owner.
//! No IPC endpoint, filesystem path, SAF grant or external app identifier can construct
//! this controller. The platform must retain its reviewed root and real IO workers;
//! Provider closure below never asserts those external workers have joined.

use super::folder_read::ApprovedExport;
use super::folder_read_audience::{self, FolderAudience};
use super::{CenteralService, ResourceKey, Response, RetirementStatus, ServiceRuntime};
use centeral_sdk::live_folder::{
    self as wire, FolderReadOperation, FolderReadResult, FolderReadTicket, FolderReadsRetired,
};
use centeral_sdk::live_folder_policy::{
    FolderPolicy, FolderPolicyPreview, FolderPolicyState, FolderPolicyUpdate,
};
use centeral_sdk::protocol::{EventRecord, SessionRecord};
use sha2::{Digest, Sha256};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::watch;

type Result<T> = std::result::Result<T, String>;

/// Exact local reservation, selected root generation and resource ownership.
/// `root_identity` is opaque platform-owned evidence, never a path or remote URI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderExportIdentity {
    pub id: String,
    pub revision: u64,
    pub account: String,
    pub device: String,
    pub app: String,
    pub resource: ResourceKey,
    pub public_key: String,
    pub root_identity: String,
}
impl FolderExportIdentity {
    fn approved(&self) -> Result<ApprovedExport> {
        wire::validate_id(&self.id).map_err(|_| "Invalid folder export identity")?;
        wire::validate_id(&self.root_identity).map_err(|_| "Invalid folder root identity")?;
        if self.revision == 0
            || self.resource.app_id != self.app
            || !centeral_sdk::protocol::validate_app_id(&self.app)
            || !centeral_sdk::protocol::validate_resource_id(&self.resource.resource_id)
            || [&self.account, &self.device, &self.public_key]
                .iter()
                .any(|value| {
                    value.len() != 64
                        || !value
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                })
        {
            return Err("Invalid folder owner or resource identity".into());
        }
        Ok(ApprovedExport {
            id: self.id.clone(),
            revision: self.revision,
            account: self.account.clone(),
            device: self.device.clone(),
            app: self.app.clone(),
            resource: self.resource.clone(),
            public_key: self.public_key.clone(),
            root_identity: self.root_identity.clone(),
        })
    }
}

/// Constructed only from the actual retained runtime, not an endpoint or lookup.
#[derive(Clone)]
pub struct FolderReadController {
    runtime: ServiceRuntime,
    service: CenteralService,
    instance: String,
}
/// Durable continuity evidence supplied only by the trusted adapter after its
/// actual tree query and retained READ grant validation. This is not a URI grant
/// or a public SDK approval operation. Provider contracts identify documents;
/// no Linux inode or physical-snapshot equivalence is claimed for SAF.
pub struct FolderPolicyRootProof {
    digest: String,
}
impl FolderPolicyRootProof {
    pub fn saf_document_tree(
        authority: &str,
        tree_document_id: &str,
        root_document_id: &str,
    ) -> Result<Self> {
        if authority.is_empty()
            || authority.len() > 255
            || authority.contains(['/', ':'])
            || tree_document_id.is_empty()
            || tree_document_id.len() > 4096
            || root_document_id != tree_document_id
            || [authority, tree_document_id, root_document_id]
                .iter()
                .any(|value| value.chars().any(char::is_control))
        {
            return Err("Invalid observed SAF tree identity".into());
        }
        let bytes = serde_json::to_vec(&(
            "android-saf-root-v1",
            authority,
            tree_document_id,
            root_document_id,
        ))
        .map_err(|_| "SAF identity unavailable")?;
        Ok(Self {
            digest: hex::encode(Sha256::digest(bytes)),
        })
    }
}
/// Single-use platform approval. It is intentionally not Clone or serializable.
/// This proves original Provider ownership checks only; the platform is responsible
/// for explicit user review and its retained, separately joined root capability.
pub struct FolderRootReview {
    controller: FolderReadController,
    identity: FolderExportIdentity,
    approved: ApprovedExport,
    audience: FolderAudience,
    initial_policy: FolderPolicyState,
    policy_root: Option<String>,
    policy_intent: Option<FolderPolicyUpdate>,
}
pub struct FolderReadLease {
    controller: FolderReadController,
    identity: FolderExportIdentity,
    approved: ApprovedExport,
    audience: Option<FolderAudience>,
    stopped: AtomicBool,
    stop_signal: watch::Sender<bool>,
}
/// Filtered original-export events; cursor also advances over unrelated app
/// events without exposing them. This is not a filesystem work or reply lease.
#[derive(Clone, Debug)]
pub struct FolderHostEvents {
    pub after_sequence: u64,
    pub events: Vec<EventRecord>,
}
/// Prefix acknowledgement and an explicitly retired export epoch are distinct.
/// Epoch retirement is never synthesized into a requested-prefix receipt.
#[derive(Debug, PartialEq, Eq)]
pub enum FolderRetirementOutcome {
    Acknowledged(FolderReadsRetired),
    EpochRetired {
        export_id: String,
        export_revision: u64,
    },
}

/// Produced only after the original Provider's session/output cleanup returns.
/// This is not remote filesystem closure or a Kotlin/OS worker join receipt.
pub struct FolderProviderClosure {
    provider_instance: String,
    identity: FolderExportIdentity,
}
impl FolderProviderClosure {
    pub fn provider_instance(&self) -> &str {
        &self.provider_instance
    }
    pub fn identity(&self) -> &FolderExportIdentity {
        &self.identity
    }
}

impl ServiceRuntime {
    pub fn folder_read_controller(&self) -> Result<FolderReadController> {
        if self.retirement.status() != RetirementStatus::Active {
            return Err("Folder Provider is retiring".into());
        }
        let service = self
            .tasks
            .managed_service
            .as_ref()
            .ok_or("Runtime has no retained folder service")?
            .clone();
        let controller = FolderReadController {
            runtime: self.clone(),
            instance: service.folder_reads.instance.clone(),
            service,
        };
        controller.active()?;
        Ok(controller)
    }
}
impl FolderReadController {
    pub fn provider_instance(&self) -> &str {
        &self.instance
    }
    fn original(&self) -> Result<()> {
        if self.service.folder_reads.instance != self.instance {
            return Err("Original folder Provider is unavailable".into());
        }
        Ok(())
    }
    fn active(&self) -> Result<()> {
        self.original()?;
        if self.runtime.retirement.status() != RetirementStatus::Active {
            return Err("Folder Provider is retiring".into());
        }
        Ok(())
    }
    /// Call only after the trusted platform owns its explicit local reservation and
    /// selected root capability. No filesystem/grant validation is inferred here.
    pub async fn prepare(&self, identity: FolderExportIdentity) -> Result<FolderRootReview> {
        self.prepare_inner(identity, None).await
    }
    pub async fn prepare_with_policy_root(
        &self,
        identity: FolderExportIdentity,
        proof: FolderPolicyRootProof,
    ) -> Result<FolderRootReview> {
        self.prepare_inner(identity, Some(proof.digest)).await
    }
    async fn prepare_inner(
        &self,
        identity: FolderExportIdentity,
        policy_root: Option<String>,
    ) -> Result<FolderRootReview> {
        self.active()?;
        let approved = identity.approved()?;
        self.service.validate_folder_approval(&approved).await?;
        let audience = {
            let state = self.service.state.lock().await;
            if state.local_public_key != approved.account
                || state.current_device_id != approved.device
            {
                return Err("Original folder owner changed during review".into());
            }
            let mut audience = folder_read_audience::capture(&state, &approved);
            audience.policy = Some(super::folder_read_policy::prospective(
                &state,
                &self.service.persistent_forward_instance,
                &approved,
                policy_root.as_deref(),
                None,
            )?);
            audience.policy_current = true;
            audience.policy_prospective = true;
            audience
        };
        self.active()?;
        let initial_policy = audience
            .policy
            .clone()
            .ok_or("Folder policy review unavailable")?;
        Ok(FolderRootReview {
            controller: self.clone(),
            identity,
            approved,
            audience,
            initial_policy,
            policy_root,
            policy_intent: None,
        })
    }
    /// Recover only an already existing exact export after an uncertain approval reply.
    /// This never creates, reapproves or resumes an export; the returned lease is cleanup-only.
    pub async fn recover(&self, identity: FolderExportIdentity) -> Result<FolderReadLease> {
        self.original()?;
        let approved = identity.approved()?;
        self.service.recover_folder_export(&approved).await?;
        Ok(FolderReadLease {
            controller: self.clone(),
            identity,
            approved,
            audience: None,
            stopped: AtomicBool::new(true),
            stop_signal: watch::channel(true).0,
        })
    }
    pub async fn approve(&self, review: FolderRootReview) -> Result<FolderReadLease> {
        self.active()?;
        if self.instance != review.controller.instance
            || !Arc::ptr_eq(&self.runtime.tasks, &review.controller.runtime.tasks)
        {
            return Err("Folder review belongs to another Provider".into());
        }
        self.service
            .approve_folder_export_with_policy(
                review.approved.clone(),
                review.policy_root.clone(),
                review.policy_intent.clone(),
                |state| {
                    folder_read_audience::confirm(state, &review.approved, &review.audience)?;
                    let actual = super::folder_read_policy::prospective(
                        state,
                        &self.service.persistent_forward_instance,
                        &review.approved,
                        review.policy_root.as_deref(),
                        review.policy_intent.as_ref(),
                    )?;
                    if review.audience.policy.as_ref() != Some(&actual) {
                        return Err("Folder policy review changed".into());
                    }
                    Ok(())
                },
            )
            .await?;
        // Preserve a committed approval even if Stop begins immediately afterward.
        // The returned original owner is still required for cleanup; active() fences new IO.
        Ok(FolderReadLease {
            controller: review.controller,
            identity: review.identity,
            approved: review.approved,
            audience: Some(review.audience),
            stopped: AtomicBool::new(false),
            stop_signal: watch::channel(false).0,
        })
    }
}
impl FolderRootReview {
    pub fn identity(&self) -> &FolderExportIdentity {
        &self.identity
    }
    pub fn provider_instance(&self) -> &str {
        self.controller.provider_instance()
    }
    pub fn audience(&self) -> &FolderAudience {
        &self.audience
    }
    pub async fn preview_policy(&mut self, policy: FolderPolicy) -> Result<FolderPolicyPreview> {
        self.controller.active()?;
        let state = self.controller.service.state.lock().await;
        folder_read_audience::confirm(&state, &self.approved, &self.audience)?;
        let preview = super::folder_read_policy::preview_owned(
            &state,
            &self.controller.service.persistent_forward_instance,
            &self.approved,
            self.policy_root.as_deref(),
            policy,
        )?;
        let projected = super::folder_read_policy::prospective(
            &state,
            &self.controller.service.persistent_forward_instance,
            &self.approved,
            self.policy_root.as_deref(),
            Some(&preview.update),
        )?;
        self.policy_intent = Some(preview.update.clone());
        self.audience.policy = Some(projected);
        self.audience.policy_current = true;
        self.audience.policy_prospective = true;
        Ok(preview)
    }
    pub async fn clear_policy_preview(&mut self) -> Result<FolderAudience> {
        self.controller.active()?;
        let state = self.controller.service.state.lock().await;
        folder_read_audience::confirm(&state, &self.approved, &self.audience)?;
        let current = super::folder_read_policy::prospective(
            &state,
            &self.controller.service.persistent_forward_instance,
            &self.approved,
            self.policy_root.as_deref(),
            None,
        )?;
        if current != self.initial_policy {
            return Err("Folder policy review changed".into());
        }
        self.policy_intent = None;
        self.audience.policy = Some(current);
        self.audience.policy_current = true;
        self.audience.policy_prospective = true;
        Ok(self.audience.clone())
    }
}
impl FolderReadLease {
    pub fn identity(&self) -> &FolderExportIdentity {
        &self.identity
    }
    pub fn provider_instance(&self) -> &str {
        self.controller.provider_instance()
    }
    /// These targets use the SDK registration instance internally; the public
    /// controller provider_instance remains the distinct retained Registry proof.
    fn policy_target(&self) -> centeral_sdk::live_folder_policy::FolderPolicyTarget {
        centeral_sdk::live_folder_policy::FolderPolicyTarget {
            provider_instance: self.controller.service.persistent_forward_instance.clone(),
            export_id: self.approved.id.clone(),
            export_revision: self.approved.revision,
        }
    }
    pub async fn policy(&self) -> Result<FolderPolicyState> {
        self.active()?;
        match self
            .controller
            .service
            .get_folder_policy(&self.approved.app, self.policy_target())
            .await
        {
            Response::FolderPolicy(value) => Ok(value),
            _ => Err("Original folder policy unavailable".into()),
        }
    }
    pub async fn preview_policy(&self, policy: FolderPolicy) -> Result<FolderPolicyPreview> {
        self.active()?;
        let request = centeral_sdk::live_folder_policy::FolderPolicyPreviewRequest {
            target: self.policy_target(),
            policy,
        };
        match self
            .controller
            .service
            .preview_folder_policy(&self.approved.app, request)
            .await
        {
            Response::FolderPolicyPreview(value) => Ok(value),
            _ => Err("Original folder policy review unavailable".into()),
        }
    }
    pub async fn update_policy(&self, update: FolderPolicyUpdate) -> Result<FolderPolicyState> {
        self.active()?;
        if update.scope.target != self.policy_target() {
            return Err("Original folder policy target changed".into());
        }
        match self
            .controller
            .service
            .update_folder_policy_with_stop(&self.approved.app, update, Some(&self.stop_signal))
            .await
        {
            Response::FolderPolicy(value) => Ok(value),
            _ => Err(
                "Folder policy review changed or persistence failed; query original policy".into(),
            ),
        }
    }
    /// Caller retains this operation until its actual outcome, including a
    /// saved-local/notification-pending error. Recovery leases cannot publish.
    pub async fn publish(&self) -> Result<()> {
        self.active()?;
        let audience = self
            .audience
            .as_ref()
            .ok_or("Cleanup-only folder lease cannot publish")?;
        self.controller
            .service
            .publish_reviewed_folder_export(&self.approved, audience, &self.stop_signal)
            .await
    }
    pub fn request_stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.stop_signal.send_replace(true);
    }
    fn active(&self) -> Result<()> {
        self.controller.active()?;
        if self.stopped.load(Ordering::Acquire) {
            return Err("Shared folder is stopping".into());
        }
        Ok(())
    }
    fn record(&self, response: Response, ticket: Option<&str>) -> Result<FolderReadTicket> {
        match response {
            Response::FolderRead(record)
                if record.export_id == self.identity.id
                    && record.export_revision == self.identity.revision
                    && ticket.is_none_or(|ticket| ticket == record.id) =>
            {
                Ok(record)
            }
            Response::Error { .. } => {
                Err("Original folder operation is unavailable or changed".into())
            }
            _ => Err("Unexpected folder operation response".into()),
        }
    }
    pub async fn wait_host_events(
        &self,
        after_sequence: u64,
        limit: u32,
        timeout_ms: u64,
    ) -> Result<FolderHostEvents> {
        self.active()?;
        let mut stopped = self.stop_signal.subscribe();
        let wait_stop = async {
            loop {
                if *stopped.borrow() || stopped.changed().await.is_err() {
                    return;
                }
            }
        };
        let (after_sequence, events) = tokio::select! {
            biased;
            _ = wait_stop => return Err("Original folder host is stopping".into()),
            _ = self.controller.runtime.retirement.wait_retiring() => return Err("Original folder Provider is retiring".into()),
            value = self.controller.service.folder_host_events(&self.approved, after_sequence, limit, timeout_ms) => value?,
        };
        self.active()?;
        Ok(FolderHostEvents {
            after_sequence,
            events,
        })
    }
    pub async fn accept_session(&self, requested: &SessionRecord) -> Result<()> {
        self.active()?;
        self.controller
            .service
            .accept_folder_session(&self.approved, requested)
            .await
    }
    pub async fn reject_session(&self, requested: &SessionRecord) -> Result<()> {
        self.controller.original()?;
        self.controller
            .service
            .reject_folder_session(&self.approved, requested)
            .await
    }
    pub async fn close_session(&self, session: &str) -> Result<()> {
        self.controller.original()?;
        self.controller
            .service
            .close_folder_adapter_session(&self.approved, session)
            .await
    }
    pub async fn begin(
        &self,
        session: String,
        request_id: u64,
        operation: FolderReadOperation,
    ) -> Result<FolderReadTicket> {
        self.active()?;
        let record = self.record(
            self.controller
                .service
                .begin_folder_read(
                    &self.identity.app,
                    self.identity.id.clone(),
                    self.identity.revision,
                    session.clone(),
                    request_id,
                    operation.clone(),
                )
                .await,
            None,
        )?;
        if record.session_id != session
            || record.request_id != request_id
            || record.operation != operation
        {
            return Err("Folder operation identity changed".into());
        }
        Ok(record)
    }
    /// Exactly one initial adapter admission; caller must retain the resulting IO owner
    /// The original ticket claim is consumed even if this future/response is cancelled;
    /// an uncertain admission must be closed/recovered, never replayed.
    pub async fn admit_io(
        &self,
        ticket: &str,
    ) -> Result<(FolderReadTicket, watch::Receiver<bool>)> {
        self.active()?;
        let value = self
            .controller
            .service
            .claim_folder_adapter_ticket(&self.approved, ticket)
            .await?;
        self.active()?;
        Ok(value)
    }
    /// Recheck live policy for the same original ticket before later platform IO.
    pub async fn watch(&self, ticket: &str) -> Result<(FolderReadTicket, watch::Receiver<bool>)> {
        self.active()?;
        let value = self
            .controller
            .service
            .lease_folder_ticket(&self.approved, ticket, true)
            .await?;
        self.active()?;
        Ok(value)
    }
    pub async fn get(&self, ticket: &str) -> Result<FolderReadTicket> {
        self.controller.original()?;
        Ok(self
            .controller
            .service
            .lease_folder_ticket(&self.approved, ticket, false)
            .await?
            .0)
    }
    pub async fn output(
        &self,
        ticket: String,
        sequence: u64,
        result: FolderReadResult,
    ) -> Result<FolderReadTicket> {
        self.active()?;
        self.controller
            .service
            .lease_folder_ticket(&self.approved, &ticket, true)
            .await?;
        self.active()?;
        self.record(
            self.controller
                .service
                .folder_read_output(&self.identity.app, ticket.clone(), sequence, result)
                .await,
            Some(&ticket),
        )
    }
    pub async fn close(&self, ticket: &str) -> Result<FolderReadTicket> {
        self.controller.original()?;
        self.controller
            .service
            .lease_folder_ticket(&self.approved, ticket, false)
            .await?;
        self.record(
            self.controller
                .service
                .get_folder_read(&self.identity.app, ticket, true)
                .await,
            Some(ticket),
        )
    }
    pub async fn join_output(&self, ticket: &str) -> Result<()> {
        self.controller.original()?;
        self.controller
            .service
            .lease_folder_ticket(&self.approved, ticket, false)
            .await?;
        self.controller
            .service
            .join_folder_read_output(&self.identity.app, ticket)
            .await
    }
    /// Latch local admission synchronously when this future is first polled, then
    /// stop the exact Provider export. Cancellation leaves this lease stopped.
    pub async fn stop(&self) -> Result<()> {
        self.request_stop();
        self.controller.original()?;
        let stopped = self
            .controller
            .service
            .stop_folder_export(
                &self.identity.app,
                &self.identity.id,
                self.identity.revision,
            )
            .await;
        let withdrawn = self
            .controller
            .service
            .publish_folder_export(&self.approved, false)
            .await;
        combine_cleanup(stopped, withdrawn)
    }
    pub async fn stop_and_join(&self) -> Result<FolderProviderClosure> {
        self.request_stop();
        self.controller.original()?;
        // Withdrawal failure must not skip independent original session/sender
        // cleanup. Both errors remain debt; no successful closure is fabricated.
        let stopped = self.stop().await;
        let joined = self
            .controller
            .service
            .stop_and_join_folder_export(
                &self.identity.app,
                &self.identity.id,
                self.identity.revision,
            )
            .await;
        combine_cleanup(stopped, joined)?;
        Ok(FolderProviderClosure {
            provider_instance: self.controller.instance.clone(),
            identity: self.identity.clone(),
        })
    }
    pub async fn retire(&self, session: &str, through: u64) -> Result<FolderRetirementOutcome> {
        self.controller.original()?;
        let response = self
            .controller
            .service
            .retire_folder_reads(
                &self.identity.app,
                &self.identity.id,
                self.identity.revision,
                session,
                through,
            )
            .await;
        retirement_outcome(
            response,
            &self.identity.id,
            self.identity.revision,
            session,
            through,
        )
    }
}

fn combine_cleanup(first: Result<()>, second: Result<()>) -> Result<()> {
    match (first, second) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(first), Err(second)) if first == second => Err(first),
        (Err(first), Err(second)) => Err(format!("{first}; {second}")),
    }
}

fn retirement_outcome(
    response: Response,
    export_id: &str,
    export_revision: u64,
    session: &str,
    through: u64,
) -> Result<FolderRetirementOutcome> {
    match response {
        Response::FolderReadsRetired(record)
            if record.export_id == export_id
                && record.export_revision == export_revision
                && record.session_id == session
                && record.through_request == through =>
        {
            Ok(FolderRetirementOutcome::Acknowledged(record))
        }
        Response::Error { code, .. } if code == "folder_epoch_retired" => {
            Ok(FolderRetirementOutcome::EpochRetired {
                export_id: export_id.into(),
                export_revision,
            })
        }
        Response::Error { .. } => {
            Err("Original folder settlement is still pending or unavailable".into())
        }
        _ => Err("Unexpected folder retirement response".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_epoch_retirement_is_not_a_fabricated_prefix_receipt() {
        let record = FolderReadsRetired {
            export_id: "original".into(),
            export_revision: 3,
            session_id: "session".into(),
            through_request: 7,
        };
        assert_eq!(
            retirement_outcome(
                Response::FolderReadsRetired(record.clone()),
                "original",
                3,
                "session",
                7
            )
            .unwrap(),
            FolderRetirementOutcome::Acknowledged(record.clone())
        );
        for (id, revision, session, through) in [
            ("replacement", 3, "session", 7),
            ("original", 4, "session", 7),
            ("original", 3, "other", 7),
            ("original", 3, "session", 8),
        ] {
            assert!(
                retirement_outcome(
                    Response::FolderReadsRetired(record.clone()),
                    id,
                    revision,
                    session,
                    through
                )
                .is_err()
            );
        }
        let retired = retirement_outcome(
            Response::Error {
                code: "folder_epoch_retired".into(),
                message: "ignored diagnostic content".into(),
            },
            "original",
            3,
            "session",
            99,
        )
        .unwrap();
        assert_eq!(
            retired,
            FolderRetirementOutcome::EpochRetired {
                export_id: "original".into(),
                export_revision: 3
            }
        );
        for code in [
            "folder_read",
            "permission_denied",
            "unknown",
            "folder_epoch_retired_extra",
        ] {
            assert!(
                retirement_outcome(
                    Response::Error {
                        code: code.into(),
                        message: "folder_epoch_retired".into()
                    },
                    "original",
                    3,
                    "session",
                    7
                )
                .is_err()
            );
        }
        assert!(retirement_outcome(Response::Applied, "original", 3, "session", 7).is_err());
    }
}

#[cfg(all(test, feature = "mesh-core", target_os = "linux"))]
#[path = "folder_read_guarded_requester_tests.rs"]
pub(super) mod guarded_requester_tests;

#[cfg(all(feature="mesh-core",any(target_os="android",all(test,target_os="linux"))))]
pub struct FolderReadWakeHost{controller:FolderReadController,original:super::read_wake::HostToken}
#[cfg(all(feature="mesh-core",any(target_os="android",all(test,target_os="linux"))))]
impl FolderReadController{
    pub async fn retire_cold_reviewed_read(&self,identity:FolderExportIdentity,old_instance:&str,proof:FolderPolicyRootProof)->Result<bool>{
        if !cfg!(feature="reviewed-read-wake"){return Err("Reviewed READ wake capability unavailable".into())}
        self.active()?;
        let approved=identity.approved()?;
        self.service.retire_cold_read(&approved,old_instance,&proof.digest).await
    }
    pub async fn attach_read_wake_host(&self,account:&str,device:&str)->Result<FolderReadWakeHost>{
        if !cfg!(feature="reviewed-read-wake"){return Err("Reviewed READ wake capability unavailable".into())}
        self.active()?;
        let state=self.service.state.lock().await;
        if state.local_public_key!=account||state.current_device_id!=device{return Err("Original READ wake owner changed".into())}
        let original=self.service.read_wake.attach()?;
        drop(state);self.active()?;
        Ok(FolderReadWakeHost{controller:self.clone(),original})
    }
}
#[cfg(all(feature="mesh-core",any(target_os="android",all(test,target_os="linux"))))]
impl FolderReadWakeHost{
    pub async fn next(&self)->Result<Option<centeral_sdk::read_wake::Query>>{
        self.controller.active()?;
        let q=self.controller.service.read_wake.next(&self.controller.service,&self.original).await?;
        self.controller.active()?;Ok(q)
    }
    pub async fn complete(&self,id:&str,hint:centeral_sdk::read_wake::Outcome,observed:Option<&FolderExportIdentity>)->Result<()>{
        self.controller.active()?;
        let observed=observed.map(FolderExportIdentity::approved).transpose()?;
        self.controller.service.read_wake.complete(&self.controller.service,&self.original,id,hint,observed).await
    }
}

#[cfg(all(test,feature="reviewed-read-wake",feature="mesh-core",target_os="linux"))]
mod reviewed_read_cold_tests {
    use super::*;
    use crate::service::start_with_pairing_and_device_identity_at;
    use centeral_sdk::{Handler,live_folder_policy::{FolderGrant,FolderPrincipal,FolderRights},
        protocol::{AppRegistration,ResourceRegistration,ResourceKind,Request}};
    use std::collections::BTreeMap;
    use sha2::{Digest,Sha256};

    fn owned_identity(dir:&std::path::Path)->([u8;32],String,String){
        let seed:[u8;32]=Sha256::digest(dir.as_os_str().as_encoded_bytes()).into();
        let account=hex::encode(peeroxide::KeyPair::from_seed(seed).public_key);
        let device=hex::encode(peeroxide::KeyPair::from_seed(Sha256::digest(seed).into()).public_key);
        (seed,account,device)
    }
    #[tokio::test]
    #[ignore="owned child provider only"]
    async fn cold_read_original_child()->Result<()>{
        let dir=std::path::PathBuf::from(std::env::var_os("CENTERAL_COLD_READ_FIXTURE").ok_or("Owned fixture required")?);
        let mode=std::env::var("CENTERAL_COLD_READ_MODE").map_err(|_|"Owned mode required")?;
        assert!(matches!(mode.as_str(),"abrupt"|"graceful"));
        let root=dir.join("store");
        let endpoint=dir.join("runtime/centeral/endpoint.json");
        std::fs::create_dir_all(endpoint.parent().ok_or("Fixture endpoint parent absent")?).map_err(|e|e.to_string())?;
        let (seed,account,device)=owned_identity(&dir);
        let runtime=start_with_pairing_and_device_identity_at(root,None,Some(account.clone()),Some(seed),Some(device.clone()),&endpoint).await?;
        let app=centeral_sdk::read_wake::APP;
        let controller=runtime.folder_read_controller()?;
        // Trusted actual service setup. Native raw APP fence is not relaxed
        // for this owned cold-provider fixture.
        if !matches!(controller.service.handle(app,Request::RegisterApp(AppRegistration{
            display_name:"Shared folders".into(),protocols:vec![centeral_sdk::live_folder::PROTOCOL.into()]
        })).await,Response::App(_)){return Err("Owned cold fixture registration failed".into());}
        let Response::Resource(resource)=controller.service.handle(app,Request::RegisterResource(ResourceRegistration{
            id:"owned-cold-read".into(),display_name:"Owned cold READ".into(),kind:ResourceKind::BlobStore,metadata:BTreeMap::new()
        })).await else{return Err("Owned cold fixture resource failed".into());};
        let identity=FolderExportIdentity{id:"a".repeat(32),revision:1,account:account.clone(),device,app:app.into(),resource:resource.key.clone(),
            public_key:resource.public_key.clone(),root_identity:"b".repeat(32)};
        let instance=controller.provider_instance().to_string();
        assert_ne!(instance,controller.service.persistent_forward_instance);
        let mut review=controller.prepare_with_policy_root(identity.clone(),FolderPolicyRootProof::saf_document_tree("owned.fixture","tree","tree")?).await?;
        let read=FolderRights{read:true,write:false};
        review.preview_policy(FolderPolicy{version:1,ceiling:read,grants:vec![FolderGrant{principal:FolderPrincipal::Account{account},rights:read}]}).await?;
        let lease=controller.approve(review).await?;lease.publish().await?;
        let receipt=serde_json::to_vec(&(instance,resource.key,resource.public_key)).map_err(|e|e.to_string())?;
        use std::io::Write;
        let mut file=std::fs::File::create(dir.join("published.json")).map_err(|e|e.to_string())?;
        file.write_all(&receipt).and_then(|_|file.sync_all()).map_err(|e|e.to_string())?;
        // Abrupt process exit intentionally skips all Rust/runtime destructors.
        if mode=="abrupt"{std::process::exit(0)}
        drop(lease);drop(controller);runtime.shutdown().await;Ok(())
    }
    #[tokio::test]
    async fn cold_read_exact_previous_provider_scope_and_root()->Result<()>{
        for mode in ["abrupt","graceful"]{
            let dir=tempfile::tempdir().map_err(|e|e.to_string())?;
            let directory=dir.path();
            let (seed,account,device)=owned_identity(directory);
            let status=std::process::Command::new(std::env::current_exe().map_err(|e|e.to_string())?)
                .args(["--exact","service::folder_read_platform::reviewed_read_cold_tests::cold_read_original_child","--ignored","--nocapture"])
                .env("CENTERAL_COLD_READ_FIXTURE",directory).env("CENTERAL_COLD_READ_MODE",mode)
                .status().map_err(|e|e.to_string())?;
            assert!(status.success(),"Original child failed");
            let (instance,resource,public_key):(String,ResourceKey,String)=serde_json::from_slice(
                &std::fs::read(directory.join("published.json")).map_err(|e|e.to_string())?).map_err(|e|e.to_string())?;
            let identity=FolderExportIdentity{id:"a".repeat(32),revision:1,account:account.clone(),device:device.clone(),app:centeral_sdk::read_wake::APP.into(),
                resource,public_key,root_identity:"b".repeat(32)};
            let endpoint=directory.join("runtime/centeral/endpoint.json");
            let runtime=start_with_pairing_and_device_identity_at(directory.join("store"),None,Some(account),Some(seed),Some(device),&endpoint).await?;
            let controller=runtime.folder_read_controller()?;
            assert_ne!(controller.provider_instance(),instance);
            assert!(controller.retire_cold_reviewed_read(identity.clone(),&"f".repeat(32),
                FolderPolicyRootProof::saf_document_tree("owned.fixture","tree","tree")?).await.is_err());
            assert!(controller.retire_cold_reviewed_read(identity.clone(),&instance,
                FolderPolicyRootProof::saf_document_tree("owned.fixture","different","different")?).await.is_err());
            let old=controller.retire_cold_reviewed_read(identity.clone(),&instance,FolderPolicyRootProof::saf_document_tree("owned.fixture","tree","tree")?).await?;
            assert_eq!(old,mode=="abrupt","Only abrupt active original grants continuity evidence");
            let replay=controller.retire_cold_reviewed_read(identity,&instance,FolderPolicyRootProof::saf_document_tree("owned.fixture","tree","tree")?).await?;
            assert!(!replay,"Already retired original cannot mint new reattachment proof");
            drop(controller);runtime.shutdown().await;
        }
        Ok(())
    }
}
