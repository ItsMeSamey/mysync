//! Upload-specific authority on the original folder/session registry. No disk IO.
//! This child module shares the existing claim/retirement machinery, never a
//! second routing registry. Cleanup responses do not authorize new mutations.
use super::*;
use centeral_sdk::live_folder_upload as upload;
#[cfg(any(target_os = "android", test))]
#[path = "folder_upload_android_broker.rs"]
pub(in crate::service) mod android_broker;

fn original<'a>(
    state: &ServiceState,
    tables: &'a Tables,
    approved: &ApprovedExport,
    session: &str,
    mutation: bool,
) -> Result<&'a SessionClaim> {
    let export = tables
        .exports
        .get(&approved.id)
        .ok_or("Original upload export unavailable")?;
    let claim = tables
        .sessions
        .get(session)
        .ok_or("Original upload session unavailable")?;
    let current = state
        .sessions
        .iter()
        .find(|row| row.id == session && row.owner_app == approved.app)
        .ok_or("Original upload session unavailable")?;
    let Some([route]) = state.session_routes.get(session).map(Vec::as_slice) else {
        return Err("Original upload route unavailable".into());
    };
    if state.local_public_key != approved.account
        || state.current_device_id != approved.device
        || export.approved != *approved
        || claim.export != *approved
        || current.protocol != upload::PROTOCOL
        || !CenteralService::same_session_identity(current, &claim.session)
        || current.status != SessionStatus::Open
        || route.status != SessionStatus::Open
        || route.initiated_by_local
        || route.account_public_key != claim.peer_account
        || route.device_id.as_deref() != Some(hex::encode(claim.peer).as_str())
    {
        return Err("Original upload identity changed".into());
    }
    if mutation
        && (tables.stopped
            || export.closed
            || export.uploads.is_none()
            || !claim_current(state, claim))
    {
        return Err("Original upload permission retired".into());
    }
    Ok(claim)
}
impl CenteralService {
    /// Observes the same original registry bit used by upload admission. This
    /// returns no capability and performs no approval or IO.
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(in crate::service) fn folder_uploads_armed(
        &self,
        state: &ServiceState,
        approved: &ApprovedExport,
        stopped: &watch::Sender<bool>,
    ) -> Result<bool> {
        self.folder_reads.with_active_admission(|| {
            let stopped = stopped.borrow();
            if *stopped {
                return Ok(false);
            }
            let tables = self
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "Upload registry unavailable")?;
            Ok(!tables.stopped
                && tables.exports.get(&approved.id).is_some_and(|export| {
                    !export.closed
                        && export.uploads.is_some()
                        && export.approved == *approved
                        && approved_current(state, approved)
                }))
        })
    }
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(in crate::service) async fn folder_upload_binding(
        &self,
        approved: &ApprovedExport,
        session: &str,
    ) -> Result<super::super::folder_upload_linux_io::Binding> {
        let state = self.state.lock().await;
        let tables = self
            .folder_reads
            .tables
            .lock()
            .map_err(|_| "Upload registry unavailable")?;
        let claim = original(&state, &tables, approved, session, false)?;
        let profile = tables
            .exports
            .get(&approved.id)
            .and_then(|row| row.uploads)
            .ok_or("Original upload profile unavailable")?
            .for_requested(
                &upload::UploadProfile::from_metadata(&claim.session.metadata)
                    .map_err(|_| "Original upload profile marker changed")?,
            )
            .map_err(|_| "Original upload protocol changed")?;
        Ok(super::super::folder_upload_linux_io::Binding {
            profile,
            provider: self.persistent_forward_instance.clone(),
            account: approved.account.clone(),
            device: approved.device.clone(),
            app: approved.app.clone(),
            resource: approved.resource.resource_id.clone(),
            public_key: approved.public_key.clone(),
            export: approved.id.clone(),
            revision: approved.revision,
            root_identity: approved.root_identity.clone(),
            session: session.into(),
            peer_account: claim.peer_account.clone(),
            peer_device: hex::encode(claim.peer),
        })
    }
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(in crate::service) async fn folder_upload_profile(
        &self,
        approved: &ApprovedExport,
        session: &str,
    ) -> Result<upload::UploadProfile> {
        Ok(self.folder_upload_binding(approved, session).await?.profile)
    }
    /// Existing Linux owner retains exact original behavior through the shared
    /// registry authority; no change to storage/probe/recovery implementation.
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(in crate::service) async fn arm_folder_uploads(
        &self,
        approved: &ApprovedExport,
        review: &centeral_sdk::live_folder_policy::FolderPolicyUpdate,
        profile: upload::UploadApproval,
        stopped: &watch::Sender<bool>,
    ) -> Result<()> {
        self.arm_folder_upload_registry(approved, review, profile, stopped, |_| Ok(()))
            .await
    }
    // Pure registry operation, no filesystem grant. Call only from a retained
    // actual platform owner after explicit reviewed write-capable root proof.
    #[cfg(any(
        all(target_os = "linux", feature = "desktop"),
        target_os = "android",
        test
    ))]
    async fn arm_folder_upload_registry(
        &self,
        approved: &ApprovedExport,
        review: &centeral_sdk::live_folder_policy::FolderPolicyUpdate,
        profile: upload::UploadApproval,
        stopped: &watch::Sender<bool>,
        platform_current: impl FnOnce(&ServiceState) -> Result<()>,
    ) -> Result<()> {
        profile.validate().map_err(|_| "Invalid upload profile")?;
        let state = self.state.lock().await;
        self.folder_reads.with_active_admission(|| {
            platform_current(&state)?;
            let stop = stopped.borrow();
            if *stop {
                return Err("Original upload approval stopped".into());
            }
            if !Self::app_accepts_protocol(&state, &approved.app, upload::PROTOCOL)
                || super::super::folder_read_policy::scope(
                    &self.persistent_forward_instance,
                    approved,
                ) != review.scope
                || super::super::folder_read_policy::revision(&state, approved)
                    != review
                        .expected_revision
                        .checked_add(1)
                        .ok_or("Policy revision exhausted")?
                || !super::super::folder_read_policy::matches_upload_policy(
                    &state,
                    &self.persistent_forward_instance,
                    approved,
                    &review.policy,
                )
            {
                return Err("Fresh upload policy review changed".into());
            }
            let mut tables = self
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "Upload registry unavailable")?;
            let export = tables
                .exports
                .get_mut(&approved.id)
                .ok_or("Original upload root unavailable")?;
            if export.closed
                || export.approved != *approved
                || !approved_current(&state, approved)
                || export.uploads.is_some_and(|original| original != profile)
            {
                return Err("Original upload approval changed".into());
            }
            export.uploads = Some(profile);
            Ok(())
        })
    }
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(in crate::service) async fn with_folder_upload_admission<T>(
        &self,
        approved: &ApprovedExport,
        session: &str,
        stopped: &watch::Sender<bool>,
        action: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let state = self.state.lock().await;
        self.folder_reads.with_active_admission(|| {
            let stop = stopped.borrow();
            if *stop {
                return Err("Original upload stopped".into());
            }
            let tables = self
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "Upload registry unavailable")?;
            let claim = original(&state, &tables, approved, session, true)?;
            let network = self
                .network
                .as_ref()
                .ok_or("Original upload transport unavailable")?;
            if !network.is_current_generation(&claim.peer, claim.generation) {
                return Err("Original upload transport retired".into());
            }
            action()
        })
    }
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(in crate::service) async fn validate_folder_upload_recovery(
        &self,
        approved: &ApprovedExport,
        session: &str,
    ) -> Result<()> {
        let state = self.state.lock().await;
        let tables = self
            .folder_reads
            .tables
            .lock()
            .map_err(|_| "Upload registry unavailable")?;
        original(&state, &tables, approved, session, false).map(|_| ())
    }
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(in crate::service) async fn send_folder_upload_reply(
        &self,
        approved: &ApprovedExport,
        session: &str,
        response: &upload::Response,
        stopped: &watch::Sender<bool>,
    ) -> Result<()> {
        let (peer, generation, profile) = {
            let state = self.state.lock().await;
            let tables = self
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "Upload registry unavailable")?;
            let claim = original(&state, &tables, approved, session, false)?;
            let profile = tables
                .exports
                .get(&approved.id)
                .and_then(|row| row.uploads)
                .ok_or("Original upload profile unavailable")?
                .for_requested(
                    &upload::UploadProfile::from_metadata(&claim.session.metadata)
                        .map_err(|_| "Original upload profile marker changed")?,
                )
                .map_err(|_| "Original upload protocol changed")?;
            (claim.peer, claim.generation, profile)
        };
        let payload = response
            .encode_for(&profile)
            .map_err(|_| "Invalid upload response")?;
        let frame = SessionPayloadFrameRef {
            frame: "session_payload",
            app_id: &approved.app,
            session_id: session,
            payload: &payload,
            datagram: false,
        };
        let (bytes, _permit) = self
            .serialize_peer_value(&frame, "Upload response exceeds peer frame")
            .await?;
        let network = self
            .network
            .as_ref()
            .ok_or("Original upload transport unavailable")?;
        let reservation = network
            .reserve_shared(peer, Some(generation), bytes)
            .await?;
        #[cfg(test)]
        self.folder_upload_before_commit(response).await;
        let live_content = matches!(
            &response.reply,
            upload::Reply::Directory { .. } | upload::Reply::Capabilities { .. }
        );
        let mut pending = {
            let state = self.state.lock().await;
            self.folder_reads.with_active_admission(|| {
                // Receipt recovery survives permission withdrawal; fresh directory
                // contents/capability disclosure must still hold current admission.
                let stop = if live_content {
                    Some(stopped.borrow())
                } else {
                    None
                };
                if stop.as_ref().is_some_and(|value| **value) {
                    return Err("Original upload stopped".into());
                }
                let tables = self
                    .folder_reads
                    .tables
                    .lock()
                    .map_err(|_| "Upload registry unavailable")?;
                let claim = original(&state, &tables, approved, session, live_content)?;
                if claim.peer != peer || claim.generation != generation {
                    return Err("Original upload route changed".into());
                }
                reservation.commit().map(|value| value.retain())
            })?
        };
        // The original Linux host Job owns this waiter before awaiting it.
        pending.settle().await
    }
}
